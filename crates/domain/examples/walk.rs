//! Example binary simulating a workflow walk with gate answers and simulated outputs.
//!
//! Usage:
//! `cargo run -p yunta-domain --example walk -- <workflow.yaml> --config <config.yaml> [--input consult=false] [--gate depth=quick] [--output nodes.sort.files=3] [--output nodes.plan.tasks=5] [--major-finding]`

use std::process::ExitCode;

use yunta_domain::check::{check_workflow, simulate_walk, CheckContext, WalkOptions};
use yunta_domain::config::parse_single_config;
use yunta_domain::expr::ExprValue;
use yunta_domain::id::{InputName, NodeId, OptionId, OutputName};
use yunta_domain::workflow::{parse_workflow, NodeKind, OutputType, Workflow};

fn sample_output(wf: &Workflow, key: &str, raw: &str) -> Option<ExprValue> {
    let (node, output) = key.strip_prefix("nodes.")?.split_once('.')?;
    let producer = wf.nodes.get(&NodeId::parse(node).ok()?)?;
    let outputs = producer.declared_outputs();
    match outputs.get(&OutputName::parse(output).ok()?)? {
        OutputType::Text => Some(ExprValue::Text(raw.to_owned())),
        OutputType::Bool => raw.parse().ok().map(ExprValue::Bool),
        OutputType::Int => raw.parse().ok().map(ExprValue::Int),
        OutputType::Paths => serde_json::from_str(raw).ok().map(ExprValue::Paths),
        OutputType::Document(_) => raw
            .parse::<u32>()
            .ok()
            .map(|n| ExprValue::DocumentCount(n.into())),
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut workflow_path = None;
    let mut config_path = None;
    let mut opts = WalkOptions::default();
    let mut outputs = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                let Some(path) = args.next() else {
                    eprintln!("--config expects a path");
                    return ExitCode::FAILURE;
                };
                config_path = Some(path);
            }
            "--gate" | "--input" | "--output" => {
                let pair = args.next();
                let Some((key, raw)) = pair.as_deref().and_then(|s| s.split_once('=')) else {
                    eprintln!("{arg} expects a name=value pair");
                    return ExitCode::FAILURE;
                };
                if arg == "--input" {
                    opts.inputs.insert(key.to_owned(), raw.to_owned());
                } else if arg == "--output" {
                    outputs.push((key.to_owned(), raw.to_owned()));
                } else if let (Ok(id), Ok(answer)) = (NodeId::parse(key), OptionId::parse(raw)) {
                    opts.gates.insert(id, answer);
                } else {
                    eprintln!("invalid gate answer for {key}");
                    return ExitCode::FAILURE;
                }
            }
            "--major-finding" => opts.simulate_major_finding = true,
            path if workflow_path.is_none() && !path.starts_with('-') => workflow_path = Some(arg),
            _ => {
                eprintln!("unexpected argument {arg}");
                return ExitCode::FAILURE;
            }
        }
    }

    let Some(wf_path) = workflow_path else {
        eprintln!("usage: walk <workflow.yaml> [--config <config.yaml>] [--input k=v] [--gate k=v] [--output k=v] [--major-finding]");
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

    opts.default_ask = config.run.default_ask;
    let checked = match check_workflow(workflow, &config, &CheckContext::default()) {
        Ok(c) => c,
        Err(diags) => {
            for d in diags {
                eprintln!("{d}");
            }
            return ExitCode::FAILURE;
        }
    };

    for (name, raw) in &opts.inputs {
        let input = InputName::parse(name)
            .ok()
            .and_then(|id| checked.workflow.inputs.get(&id));
        if !input.is_some_and(|def| yunta_domain::scheduler::input_value(def, raw).is_ok()) {
            eprintln!("unknown input or invalid value for {name}");
            return ExitCode::FAILURE;
        }
    }
    for gate in opts.gates.keys() {
        if !checked
            .workflow
            .nodes
            .get(gate)
            .is_some_and(|n| matches!(n.kind, NodeKind::Gate(_)))
        {
            eprintln!("unknown gate {gate}");
            return ExitCode::FAILURE;
        }
    }
    for (key, raw) in outputs {
        let Some(value) = sample_output(&checked.workflow, &key, &raw) else {
            eprintln!("unknown output or invalid value for {key}");
            return ExitCode::FAILURE;
        };
        opts.outputs.insert(key, value);
    }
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
    if let Some(node) = trace.blocked {
        eprintln!("preview stops at {node}. Check the inputs, outputs and forward gate answers.");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
