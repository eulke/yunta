//! Entry point for the native `yunta-desktop` application.
//!
//! Defaults to connecting to the local Unix daemon with on-demand auto-start on
//! macOS/Linux (matching CLI/TUI), reserving offline preview strictly for `--preview`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgAction, Parser};
use yunta_desktop::{default_geometry_path, launch_desktop, DaemonTarget, DesktopConfig};

const ENV_HELP: &str = "Environment:\n  YUNTA_SOCKET: local daemon Unix socket path\n  YUNTA_SERVER: default remote team server URL\n  YUNTA_TOKEN: bearer token for remote servers\n  YUNTA_BIN: path to `yunta` binary used for local auto-start\n  YUNTA_DATA_DIR: directory storing desktop-geometry.json\n  YUNTA_DAEMON_IDLE_EXIT: auto-started daemon idle-exit timeout (default 15m)";

/// Native desktop host for Yunta.
#[derive(Debug, Default, Parser)]
#[command(name = "yunta-desktop", version, about, after_help = ENV_HELP)]
struct ParsedArgs {
    /// Launch in offline preview mode without connecting to a daemon.
    #[arg(long)]
    preview: bool,

    /// Do not auto-start the local daemon if its Unix socket is unreachable.
    #[arg(long = "no-autostart")]
    #[cfg_attr(not(unix), allow(dead_code))]
    no_autostart: bool,

    /// Local daemon Unix socket path (overrides `YUNTA_SOCKET` and `YUNTA_SERVER`).
    #[arg(long, value_name = "PATH", value_parser = non_empty_path)]
    socket: Option<PathBuf>,

    /// Remote team server endpoint (overrides `YUNTA_SERVER`).
    #[arg(long, value_name = "URL", value_parser = non_empty_string)]
    server: Option<String>,

    /// Bearer token for authenticating to a remote server (overrides `YUNTA_TOKEN`).
    #[arg(long, value_name = "TOKEN", value_parser = non_empty_string)]
    token: Option<String>,

    /// Additional remote server endpoint shown in the multi-daemon switcher.
    #[arg(
        long = "remote",
        value_name = "URL",
        action = ArgAction::Append,
        value_parser = non_empty_string
    )]
    remotes: Vec<String>,

    /// File path storing persisted window geometry JSON.
    #[arg(long, value_name = "FILE", value_parser = non_empty_path)]
    geometry: Option<PathBuf>,

    /// Explicit path to the `yunta` binary used for local daemon auto-start.
    #[arg(long = "yunta-bin", value_name = "PATH", value_parser = non_empty_path)]
    yunta_bin: Option<PathBuf>,
}

fn non_empty_string(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("value cannot be empty".to_string());
    }
    Ok(raw.to_string())
}

fn non_empty_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("path cannot be empty".to_string());
    }
    Ok(PathBuf::from(raw))
}

fn main() -> ExitCode {
    let parsed = ParsedArgs::parse();
    let config = build_config_from_parsed(parsed);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("yunta-desktop: cannot initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    launch_desktop(config, rt.handle().clone());
    ExitCode::SUCCESS
}

fn build_config_from_parsed(parsed: ParsedArgs) -> DesktopConfig {
    let env_server = std::env::var("YUNTA_SERVER")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_token = std::env::var("YUNTA_TOKEN").ok();
    build_config_with_env(parsed, env_server, env_token)
}

fn build_config_with_env(
    parsed: ParsedArgs,
    env_server: Option<String>,
    env_token: Option<String>,
) -> DesktopConfig {
    let token = parsed.token.or(env_token).unwrap_or_default();

    #[cfg(unix)]
    let local_socket_target = {
        let socket = parsed
            .socket
            .clone()
            .unwrap_or_else(yunta_client::socket::default_socket_path);
        DaemonTarget::LocalSocket {
            label: "local-daemon".to_string(),
            path: socket,
            auto_start: !parsed.no_autostart,
        }
    };

    // Strict precedence: explicit CLI flags (`--preview` > `--server` > `--socket`) beat env vars.
    let target = if parsed.preview {
        DaemonTarget::OfflinePreview
    } else if let Some(endpoint) = parsed.server {
        DaemonTarget::RemoteHttp {
            label: endpoint.clone(),
            endpoint,
            token: token.clone(),
        }
    } else if parsed.socket.is_some() {
        #[cfg(unix)]
        {
            local_socket_target.clone()
        }
        #[cfg(not(unix))]
        {
            DaemonTarget::OfflinePreview
        }
    } else if let Some(endpoint) = env_server {
        DaemonTarget::RemoteHttp {
            label: endpoint.clone(),
            endpoint,
            token: token.clone(),
        }
    } else {
        #[cfg(unix)]
        {
            local_socket_target.clone()
        }
        #[cfg(not(unix))]
        {
            DaemonTarget::OfflinePreview
        }
    };

    let mut available_targets = vec![target.clone()];
    #[cfg(unix)]
    if !available_targets
        .iter()
        .any(|t| t.id() == local_socket_target.id())
    {
        available_targets.push(local_socket_target);
    }
    for endpoint in parsed.remotes {
        let remote = DaemonTarget::RemoteHttp {
            label: endpoint.clone(),
            endpoint,
            token: token.clone(),
        };
        if !available_targets.iter().any(|t| t.id() == remote.id()) {
            available_targets.push(remote);
        }
    }

    let geometry_path = parsed.geometry.or_else(|| Some(default_geometry_path()));
    DesktopConfig {
        target,
        available_targets,
        geometry_path,
        initial_session: "Today".to_string(),
        yunta_bin: parsed.yunta_bin,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse_args(args: &[String]) -> Result<ParsedArgs, clap::Error> {
        ParsedArgs::try_parse_from(
            std::iter::once("yunta-desktop").chain(args.iter().map(String::as_str)),
        )
    }

    #[test]
    fn desktop_cli_passes_debug_assert_and_exact_version() {
        let cmd = ParsedArgs::command();
        cmd.clone().debug_assert();
        assert_eq!(
            cmd.render_version(),
            format!("yunta-desktop {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn desktop_args_default_to_local_daemon_enforce_flag_precedence_and_reject_unknown_flags() {
        let default_cfg = build_config_with_env(ParsedArgs::default(), None, None);
        #[cfg(unix)]
        assert!(matches!(
            default_cfg.target,
            DaemonTarget::LocalSocket {
                auto_start: true,
                ..
            }
        ));
        #[cfg(not(unix))]
        assert_eq!(default_cfg.target, DaemonTarget::OfflinePreview);
        assert!(default_cfg.geometry_path.is_some());

        // Zero-arg parse succeeds cleanly.
        let zero_parsed = parse_args(&[]).expect("zero-arg desktop launch must parse");
        assert!(!zero_parsed.preview);

        // Explicit `--socket` MUST override `YUNTA_SERVER` env var, and `--flag=value` must work.
        let sock_parsed = parse_args(&[
            "--socket=/tmp/override.sock".to_string(),
            "--no-autostart".to_string(),
        ])
        .expect("parse --socket=...");
        let sock_cfg = build_config_with_env(
            sock_parsed,
            Some("https://env-team.example:8443".to_string()),
            None,
        );
        #[cfg(unix)]
        assert!(matches!(
            sock_cfg.target,
            DaemonTarget::LocalSocket {
                ref path,
                auto_start: false,
                ..
            } if path == &PathBuf::from("/tmp/override.sock")
        ));
        #[cfg(not(unix))]
        assert_eq!(sock_cfg.target, DaemonTarget::OfflinePreview);

        let preview_cfg = build_config_with_env(
            parse_args(&["--preview".to_string()]).expect("parse --preview"),
            Some("https://env-team.example:8443".to_string()),
            None,
        );
        assert_eq!(preview_cfg.target, DaemonTarget::OfflinePreview);

        let multi_cfg = build_config_with_env(
            parse_args(&[
                "--server=https://team.example:8443".to_string(),
                "--token".to_string(),
                "tok-1".to_string(),
                "--remote".to_string(),
                "https://staging.example:8443".to_string(),
                "--remote".to_string(),
                "https://prod.example:8443".to_string(),
            ])
            .expect("parse multi-daemon args"),
            None,
            None,
        );
        assert!(multi_cfg.target.is_remote());
        assert!(multi_cfg.available_targets.len() >= 3);

        // Unknown flags, missing values, and empty inline values must fail clearly.
        assert!(parse_args(&["--bogus-flag".to_string()]).is_err());
        assert!(parse_args(&["--socket".to_string()]).is_err());
        assert!(parse_args(&["--socket=".to_string()]).is_err());
        assert!(parse_args(&["--server=".to_string()]).is_err());
    }
}
