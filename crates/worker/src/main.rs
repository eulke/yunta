//! Entry point for the standalone `yunta-worker` binary.

use std::process::ExitCode;

use clap::Parser;
use yunta_domain::cluster::WorkerCapabilities;
use yunta_worker::{WorkerConfig, WorkerRunner};

/// Default concurrent execution slots advertised by a worker node.
const DEFAULT_MAX_SLOTS: u32 = 4;

/// Standalone remote execution worker daemon for Yunta.
#[derive(Debug, Parser, PartialEq, Eq)]
#[command(name = "yunta-worker", version, about)]
struct WorkerCli {
    /// Control-plane HTTP or HTTPS endpoint (`host:port` or URL).
    #[arg(long, value_name = "HOST:PORT", value_parser = non_empty_value)]
    server: String,

    /// Worker bearer token issued by the control plane.
    #[arg(long, value_name = "WORKER_TOKEN", value_parser = non_empty_value)]
    token: String,

    /// Optional explicit worker identifier.
    #[arg(long, value_name = "WORKER_ID", value_parser = non_empty_value)]
    id: Option<String>,

    /// Scheduling pool advertised by this worker.
    #[arg(
        long,
        value_name = "POOL",
        default_value = "linux-default",
        value_parser = non_empty_value
    )]
    pool: String,
}

fn non_empty_value(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("value cannot be empty".to_string());
    }
    Ok(raw.to_string())
}

fn main() -> ExitCode {
    let cli = WorkerCli::parse();
    let worker_id = cli
        .id
        .unwrap_or_else(|| yunta_domain::id::WorkerId::example().as_str().to_string());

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
        control_plane_endpoint: cli.server,
        worker_token: cli.token,
        capabilities: WorkerCapabilities {
            pool: cli.pool,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            max_slots: DEFAULT_MAX_SLOTS,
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn worker_cli_command_passes_debug_assert_and_exact_version() {
        let cmd = WorkerCli::command();
        cmd.clone().debug_assert();
        assert_eq!(
            cmd.render_version(),
            format!("yunta-worker {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn worker_cli_parses_flags_and_rejects_missing_empty_or_unknown() {
        let parsed = WorkerCli::try_parse_from([
            "yunta-worker",
            "--server",
            "https://cp.example:8443",
            "--token",
            "tok-123",
            "--id",
            "wrk-1",
            "--pool",
            "gpu-linux",
        ])
        .expect("valid worker args");
        assert_eq!(parsed.server, "https://cp.example:8443");
        assert_eq!(parsed.token, "tok-123");
        assert_eq!(parsed.id.as_deref(), Some("wrk-1"));
        assert_eq!(parsed.pool, "gpu-linux");

        let defaults =
            WorkerCli::try_parse_from(["yunta-worker", "--server=127.0.0.1:8443", "--token=t"])
                .expect("inline flags with default pool");
        assert_eq!(defaults.pool, "linux-default");
        assert!(defaults.id.is_none());

        assert!(WorkerCli::try_parse_from(["yunta-worker", "--server", "127.0.0.1:8443"]).is_err());
        assert!(WorkerCli::try_parse_from(["yunta-worker", "--server=", "--token=t"]).is_err());
        assert!(WorkerCli::try_parse_from([
            "yunta-worker",
            "--server=127.0.0.1:8443",
            "--token=t",
            "--bogus"
        ])
        .is_err());
    }
}
