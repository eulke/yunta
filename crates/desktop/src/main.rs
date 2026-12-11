//! Entry point for the native `yunta-desktop` application.
//!
//! Defaults to connecting to the local Unix daemon with on-demand auto-start on
//! macOS/Linux (matching CLI/TUI), reserving offline preview strictly for `--preview`.

use std::path::PathBuf;
use std::process::ExitCode;

use yunta_desktop::{default_geometry_path, launch_desktop, DaemonTarget, DesktopConfig};

const USAGE: &str = "Usage: yunta-desktop [--socket <path>] [--no-autostart] [--server <url> --token <tok>] [--remote <url>] [--preview] [--geometry <file>] [--yunta-bin <path>]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("yunta-desktop {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "yunta-desktop {}\n{USAGE}\n\nEnvironment:\n  YUNTA_SOCKET: local daemon Unix socket path\n  YUNTA_SERVER: default remote team server URL\n  YUNTA_TOKEN: bearer token for remote servers\n  YUNTA_BIN: path to `yunta` binary used for local auto-start\n  YUNTA_DATA_DIR: directory storing desktop-geometry.json\n  YUNTA_DAEMON_IDLE_EXIT: auto-started daemon idle-exit timeout (default 15m)",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    let config = match build_config_from_args(&args) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("yunta-desktop: {err}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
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

#[derive(Default)]
struct ParsedArgs {
    preview: bool,
    #[cfg_attr(not(unix), allow(dead_code))]
    no_autostart: bool,
    socket: Option<PathBuf>,
    server: Option<String>,
    token: Option<String>,
    remotes: Vec<String>,
    geometry: Option<PathBuf>,
    yunta_bin: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs::default();
    let mut i = 0usize;
    while let Some(raw) = args.get(i) {
        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (raw.as_str(), None),
        };
        let next_value = |idx: &mut usize, name: &str| -> Result<String, String> {
            if let Some(v) = inline_val.clone() {
                if v.is_empty() {
                    return Err(format!("flag `{name}` requires a non-empty value"));
                }
                return Ok(v);
            }
            let Some(v) = args.get(*idx + 1) else {
                return Err(format!("flag `{name}` requires a value"));
            };
            *idx += 1;
            Ok(v.clone())
        };
        match flag {
            "--preview" => {
                if inline_val.is_some() {
                    return Err("flag `--preview` takes no value".to_string());
                }
                parsed.preview = true;
            }
            "--no-autostart" => {
                if inline_val.is_some() {
                    return Err("flag `--no-autostart` takes no value".to_string());
                }
                parsed.no_autostart = true;
            }
            "--socket" => {
                parsed.socket = Some(PathBuf::from(next_value(&mut i, "--socket")?));
            }
            "--server" => {
                parsed.server = Some(next_value(&mut i, "--server")?);
            }
            "--token" => {
                parsed.token = Some(next_value(&mut i, "--token")?);
            }
            "--remote" => {
                parsed.remotes.push(next_value(&mut i, "--remote")?);
            }
            "--geometry" => {
                parsed.geometry = Some(PathBuf::from(next_value(&mut i, "--geometry")?));
            }
            "--yunta-bin" => {
                parsed.yunta_bin = Some(PathBuf::from(next_value(&mut i, "--yunta-bin")?));
            }
            other => {
                return Err(format!("unknown argument `{other}`"));
            }
        }
        i += 1;
    }
    Ok(parsed)
}

fn build_config_from_args(args: &[String]) -> Result<DesktopConfig, String> {
    let parsed = parse_args(args)?;
    let env_server = std::env::var("YUNTA_SERVER")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_token = std::env::var("YUNTA_TOKEN").ok();
    Ok(build_config_with_env(parsed, env_server, env_token))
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
    use super::*;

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
            ])
            .expect("parse multi-daemon args"),
            None,
            None,
        );
        assert!(multi_cfg.target.is_remote());
        assert!(multi_cfg.available_targets.len() >= 2);

        // Unknown flags and missing flag values must fail clearly rather than being silently ignored.
        assert!(parse_args(&["--bogus-flag".to_string()]).is_err());
        assert!(parse_args(&["--socket".to_string()]).is_err());
    }
}
