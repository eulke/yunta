//! Entry point for the standalone `yunta-worker` continuous execution daemon.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use tokio_util::sync::CancellationToken;
use yunta_domain::cluster::WorkerCapabilities;
use yunta_worker::daemon::{
    WorkerDaemon, WorkerDaemonConfig, DEFAULT_WORKER_HEARTBEAT_SECS, DEFAULT_WORKER_POLL_MS,
};
use yunta_worker::{WorkerConfig, WorkerRunner};

/// Default concurrent execution slots advertised by a worker node.
const DEFAULT_MAX_SLOTS: u32 = 4;

/// Standalone remote execution worker daemon for Yunta.
#[derive(Debug, Parser, PartialEq, Eq)]
#[command(name = "yunta-worker", version, about)]
struct WorkerCli {
    /// Control-plane HTTP or HTTPS endpoint (`host:port` or URL).
    #[arg(long, env = "YUNTA_WORKER_SERVER", value_name = "HOST:PORT", value_parser = non_empty_value)]
    server: String,

    /// Worker bearer token issued by the control plane.
    #[arg(long, env = "YUNTA_WORKER_TOKEN", value_name = "WORKER_TOKEN", value_parser = non_empty_value)]
    token: String,

    /// Optional explicit worker identifier.
    #[arg(long, env = "YUNTA_WORKER_ID", value_name = "WORKER_ID", value_parser = non_empty_value)]
    id: Option<String>,

    /// Scheduling pool advertised by this worker.
    #[arg(
        long,
        env = "YUNTA_WORKER_POOL",
        value_name = "POOL",
        default_value = "linux-default",
        value_parser = non_empty_value
    )]
    pool: String,

    /// Maximum concurrent execution slots advertised by this worker.
    #[arg(long, default_value_t = DEFAULT_MAX_SLOTS)]
    max_slots: u32,

    /// Interval in seconds between worker heartbeat RPCs.
    #[arg(long, default_value_t = DEFAULT_WORKER_HEARTBEAT_SECS)]
    heartbeat_secs: u64,

    /// Interval in milliseconds between empty-queue WFQ claim polls.
    #[arg(long, default_value_t = DEFAULT_WORKER_POLL_MS)]
    poll_ms: u64,

    /// Optional scratch directory hosting isolated per-run workspace clones.
    #[arg(long, env = "YUNTA_WORKER_WORK_DIR", value_name = "DIR")]
    work_dir: Option<PathBuf>,

    /// Declare that an outer VM or container confines this worker process.
    #[arg(long, env = "YUNTA_EXTERNAL_SANDBOX")]
    external_sandbox: bool,

    /// Exit cleanly after claiming and completing one run.
    #[arg(long)]
    once: bool,

    /// Register with the control plane and exit immediately without entering the poll loop.
    #[arg(long)]
    register_only: bool,
}

fn non_empty_value(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("value cannot be empty".to_string());
    }
    Ok(raw.to_string())
}

fn main() -> ExitCode {
    let cli = WorkerCli::parse();
    let worker_id = cli.id.unwrap_or_else(|| {
        let now_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis()),
        )
        .unwrap_or(0);
        let hi = u128::from(RandomState::new().build_hasher().finish());
        let lo = u128::from(RandomState::new().build_hasher().finish());
        let entropy = ((hi << 64) | lo) ^ u128::from(std::process::id());
        yunta_domain::id::WorkerId::from_parts(now_ms, entropy)
            .as_str()
            .to_string()
    });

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

    let worker_cfg = WorkerConfig {
        worker_id,
        control_plane_endpoint: cli.server,
        worker_token: cli.token,
        capabilities: WorkerCapabilities {
            pool: cli.pool,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            max_slots: cli.max_slots.max(1),
            has_env_runtime: true,
        },
    };

    if cli.register_only {
        return match rt.block_on(WorkerRunner::connect_and_register(worker_cfg)) {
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
        };
    }

    let daemon_cfg = WorkerDaemonConfig {
        worker: worker_cfg,
        heartbeat_interval: Duration::from_secs(cli.heartbeat_secs.max(1)),
        poll_interval: Duration::from_millis(cli.poll_ms.max(25)),
        work_dir: cli.work_dir,
        external_sandbox: cli.external_sandbox,
        host_paths: yunta_sandbox::host_paths::HostPaths::from_process(),
        once: cli.once,
    };

    rt.block_on(async move {
        let shutdown = CancellationToken::new();
        let sig_token = shutdown.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            sig_token.cancel();
        });

        match WorkerDaemon::run(daemon_cfg, shutdown).await {
            Ok(summary) => {
                println!(
                    "yunta-worker: stopped `{}` (runs_processed={}, checkpoints_saved={})",
                    summary.worker_id, summary.runs_processed, summary.checkpoints_saved
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("yunta-worker: daemon error: {err}");
                ExitCode::FAILURE
            }
        }
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        // best-effort: wait for Ctrl+C on non-Unix platforms.
        let _ = tokio::signal::ctrl_c().await;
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
            "--max-slots",
            "8",
            "--heartbeat-secs",
            "3",
            "--poll-ms",
            "100",
            "--once",
            "--external-sandbox",
        ])
        .expect("valid worker args");
        assert_eq!(parsed.server, "https://cp.example:8443");
        assert_eq!(parsed.token, "tok-123");
        assert_eq!(parsed.id.as_deref(), Some("wrk-1"));
        assert_eq!(parsed.pool, "gpu-linux");
        assert_eq!(parsed.max_slots, 8);
        assert_eq!(parsed.heartbeat_secs, 3);
        assert_eq!(parsed.poll_ms, 100);
        assert!(parsed.once);
        assert!(parsed.external_sandbox);

        let defaults =
            WorkerCli::try_parse_from(["yunta-worker", "--server=127.0.0.1:8443", "--token=t"])
                .expect("inline flags with default pool");
        assert_eq!(defaults.pool, "linux-default");
        assert!(defaults.id.is_none());
        assert!(!defaults.once);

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
