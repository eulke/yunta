//! Entry point for the native `yunta-desktop` application.

use std::path::PathBuf;
use std::process::ExitCode;

use yunta_desktop::{launch_desktop, DaemonTarget, DesktopConfig};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("yunta-desktop {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "yunta-desktop {}\nUsage: yunta-desktop [--server <host:port> --token <tok>] [--socket <path>] [--geometry <file>]",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    let target = if let Some(endpoint) = flag_val(&args, "--server") {
        let token = flag_val(&args, "--token").unwrap_or_default();
        DaemonTarget::RemoteHttp {
            label: endpoint.clone(),
            endpoint,
            token,
        }
    } else {
        #[cfg(unix)]
        if let Some(socket) = flag_val(&args, "--socket") {
            DaemonTarget::LocalSocket {
                label: "local-daemon".to_string(),
                path: PathBuf::from(socket),
            }
        } else {
            DaemonTarget::OfflinePreview
        }
        #[cfg(not(unix))]
        {
            DaemonTarget::OfflinePreview
        }
    };

    let geometry_path = flag_val(&args, "--geometry").map(PathBuf::from);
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

    launch_desktop(
        DesktopConfig {
            target,
            geometry_path,
            initial_session: "Today".to_string(),
        },
        rt.handle().clone(),
    );
    ExitCode::SUCCESS
}

fn flag_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|idx| args.get(idx + 1).cloned())
}
