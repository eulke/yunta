//! Micro-benchmark measuring `parse_workflow` + `check_workflow` on `fragua.yaml`.

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::parse_single_config;
use yunta_domain::workflow::parse_workflow;

/// Number of timed iterations for the median calculation.
const ITERATIONS: usize = 50;

/// Target native latency ceiling in microseconds (20 ms) for canvas edit-time checking.
const CEILING_MICROS: u128 = 20_000;

fn main() -> ExitCode {
    let wf_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/fragua/workflows/fragua.yaml");
    let cfg_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pack-config.yaml");

    let Ok(wf_src) = std::fs::read_to_string(&wf_path) else {
        eprintln!("cannot read {}", wf_path.display());
        return ExitCode::FAILURE;
    };
    let Ok(cfg_src) = std::fs::read_to_string(&cfg_path) else {
        eprintln!("cannot read {}", cfg_path.display());
        return ExitCode::FAILURE;
    };
    let Ok(cfg) = parse_single_config(&cfg_src) else {
        eprintln!("invalid fixture config");
        return ExitCode::FAILURE;
    };

    let mut samples = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        let Ok(wf) = parse_workflow(&wf_src) else {
            return ExitCode::FAILURE;
        };
        if check_workflow(wf, &cfg, &CheckContext::default()).is_err() {
            return ExitCode::FAILURE;
        }
        samples.push(start.elapsed().as_micros());
    }
    samples.sort_unstable();
    let median = samples.get(samples.len() / 2).copied().unwrap_or(0);
    let p95 = samples
        .get((samples.len() * 95) / 100)
        .copied()
        .unwrap_or(0);
    println!(
        "bench_check (fragua, {ITERATIONS}x): median={} us ({:.3} ms), p95={} us, ceiling={} us",
        median,
        (median as f64) / 1000.0,
        p95,
        CEILING_MICROS
    );
    if median > CEILING_MICROS {
        eprintln!("median {median} us exceeded ceiling {CEILING_MICROS} us");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
