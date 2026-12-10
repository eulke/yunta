//! Entry point for the standalone `yunta-worker` binary.

use std::process::ExitCode;

use yunta_domain::cluster::WorkerCapabilities;
use yunta_worker::{WorkerConfig, WorkerRunner};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("yunta-worker {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "yunta-worker {}\nUsage: yunta-worker --server <host:port> --token <worker-token> [--id <worker-id>] [--pool <pool>]",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    let Some(server) = flag_val(&args, "--server") else {
        eprintln!("yunta-worker: missing `--server <host:port>`");
        return ExitCode::from(2);
    };
    let Some(token) = flag_val(&args, "--token") else {
        eprintln!("yunta-worker: missing `--token <worker-token>`");
        return ExitCode::from(2);
    };
    let worker_id = flag_val(&args, "--id")
        .unwrap_or_else(|| yunta_domain::id::WorkerId::example().as_str().to_string());
    let pool = flag_val(&args, "--pool").unwrap_or_else(|| "linux-default".to_string());

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("yunta-worker: cannot start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let config = WorkerConfig {
        worker_id,
        control_plane_endpoint: server,
        worker_token: token,
        capabilities: WorkerCapabilities {
            pool,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            max_slots: 4,
            has_env_runtime: true,
        },
    };

    match rt.block_on(WorkerRunner::connect_and_register(config)) {
        Ok((_, node)) => {
            println!(
                "yunta-worker: registered `{}` on pool `{}`",
                node.worker_id, node.capabilities.pool
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("yunta-worker: registration failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn flag_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|idx| args.get(idx + 1).cloned())
}
