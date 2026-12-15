//! macOS Seatbelt confinement backend (`/usr/bin/sandbox-exec -p <profile>`).
//!
//! Seatbelt evaluates rules in order with last-match wins. Note that macOS
//! `sandbox-exec` requires `"localhost:<port>"` (not `"127.0.0.1:<port>"`) for
//! loopback port allowlist rules.

use std::path::{Path, PathBuf};

use crate::confinement::{
    canonicalize_best_effort, intermediate_ancestors, Confinement, Network, ProxyEndpoint,
    SandboxBackend, SandboxError, WrappedCommand,
};

/// Path to the macOS Seatbelt launcher binary.
pub const SANDBOX_EXEC_BIN: &str = "/usr/bin/sandbox-exec";

/// Renders the exact Seatbelt Scheme profile for `confinement`.
pub fn render_profile(confinement: &Confinement) -> String {
    render_profile_for(confinement, None)
}

/// Renders the Seatbelt Scheme profile for `confinement`, optionally allowing read access
/// to an absolute `program` binary (so binaries built inside `$HOME` still execute under
/// private-home confinement without exposing `$HOME`).
pub fn render_profile_for(confinement: &Confinement, program: Option<&Path>) -> String {
    let mut lines = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        // Network: deny all by default, then allow only proxy port, env endpoints, and allowed Unix sockets.
        "(deny network*)".to_string(),
    ];

    if confinement.loopback_ipc {
        lines.push("(allow network-bind (local ip \"localhost:*\"))".to_string());
        lines.push("(allow network-inbound (local ip \"localhost:*\"))".to_string());
        lines.push("(allow network-outbound (remote ip \"localhost:*\"))".to_string());
    } else if let Network::Proxy(ProxyEndpoint::LoopbackTcp { port, .. }) = &confinement.network {
        lines.push(format!(
            "(allow network-outbound (remote ip \"localhost:{port}\"))"
        ));
    }

    for ep in &confinement.env_endpoints {
        if let Some(port) = ep.loopback_port {
            lines.push(format!(
                "(allow network-outbound (remote ip \"localhost:{port}\"))"
            ));
        }
        let sock = canonicalize_best_effort(&ep.socket_path);
        lines.push(format!(
            "(allow network-outbound (literal \"{}\"))",
            escape_scheme(&sock)
        ));
    }

    for sock in &confinement.sockets {
        let canon = canonicalize_best_effort(sock);
        lines.push(format!(
            "(allow network-outbound (literal \"{}\"))",
            escape_scheme(&canon)
        ));
    }

    // Writes: deny all, allow standard devices + declared writable paths, then deny protected paths
    // and their intermediate ancestors (blocking `rename` of parent directories).
    lines.push("(deny file-write*)".to_string());
    lines.push("(allow file-write* (literal \"/dev/null\"))".to_string());
    lines.push("(allow file-write* (literal \"/dev/zero\"))".to_string());
    lines.push("(allow file-write* (literal \"/dev/tty\"))".to_string());
    lines.push("(allow file-write* (literal \"/dev/dtracehelper\"))".to_string());
    lines.push("(allow file-write* (regex #\"^/dev/fd/\"))".to_string());

    for w in &confinement.writable {
        let canon = canonicalize_best_effort(w);
        lines.push(format!(
            "(allow file-write* (subpath \"{}\"))",
            escape_scheme(&canon)
        ));
    }

    for p in &confinement.protected {
        let canon = canonicalize_best_effort(p);
        lines.push(format!(
            "(deny file-write* (subpath \"{}\"))",
            escape_scheme(&canon)
        ));
        for w in &confinement.writable {
            for ancestor in intermediate_ancestors(w, &canon) {
                lines.push(format!(
                    "(deny file-write* (literal \"{}\"))",
                    escape_scheme(&ancestor)
                ));
            }
        }
    }

    // Reads: emit broad unreadable roots first, then allow `tree`, `readable`, `writable`,
    // and executable binaries, and finally re-emit any `unreadable` path nested inside an
    // allowed root so deeper `read.deny` / `loads: run` denies always win under last-match-wins.
    let canon_tree = canonicalize_best_effort(&confinement.tree);
    let canon_readable: Vec<PathBuf> = confinement
        .readable
        .iter()
        .map(|p| canonicalize_best_effort(p))
        .collect();
    let canon_writable: Vec<PathBuf> = confinement
        .writable
        .iter()
        .map(|p| canonicalize_best_effort(p))
        .collect();
    let canon_unreadable: Vec<PathBuf> = confinement
        .unreadable
        .iter()
        .map(|p| canonicalize_best_effort(p))
        .collect();

    let is_nested_in_allowed = |u: &Path| {
        u.starts_with(&canon_tree)
            || canon_readable.iter().any(|a| u.starts_with(a))
            || canon_writable.iter().any(|a| u.starts_with(a))
    };

    for u in &canon_unreadable {
        if !is_nested_in_allowed(u) {
            lines.push(format!(
                "(deny file-read-data (subpath \"{}\"))",
                escape_scheme(u)
            ));
        }
    }
    lines.push(format!(
        "(allow file-read-data (subpath \"{}\"))",
        escape_scheme(&canon_tree)
    ));
    for r in &canon_readable {
        lines.push(format!(
            "(allow file-read-data (subpath \"{}\"))",
            escape_scheme(r)
        ));
    }
    for w in &canon_writable {
        lines.push(format!(
            "(allow file-read-data (subpath \"{}\"))",
            escape_scheme(w)
        ));
    }
    for extra_bin in [program, confinement.helper_binary.as_deref()]
        .into_iter()
        .flatten()
    {
        if extra_bin.is_absolute() {
            let canon = canonicalize_best_effort(extra_bin);
            lines.push(format!(
                "(allow file-read-data (literal \"{}\"))",
                escape_scheme(&canon)
            ));
        }
    }
    let mut nested_unreadable: Vec<&PathBuf> = canon_unreadable
        .iter()
        .filter(|u| is_nested_in_allowed(u))
        .collect();
    nested_unreadable.sort_by_key(|p| p.components().count());
    for u in nested_unreadable {
        lines.push(format!(
            "(deny file-read-data (subpath \"{}\"))",
            escape_scheme(u)
        ));
    }

    lines.join("\n") + "\n"
}

/// Wraps `(program, args)` in `/usr/bin/sandbox-exec -p <profile>`.
pub fn wrap(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
) -> Result<WrappedCommand, SandboxError> {
    let bin = PathBuf::from(SANDBOX_EXEC_BIN);
    if !bin.is_file() {
        return Err(SandboxError::Unavailable {
            backend: "seatbelt",
            reason: format!("`{SANDBOX_EXEC_BIN}` is missing"),
            remediation: "macOS confinement requires `/usr/bin/sandbox-exec`".to_string(),
        });
    }
    let profile = render_profile_for(confinement, Some(program));
    let mut wrapped_args = Vec::with_capacity(args.len() + 3);
    wrapped_args.push("-p".to_string());
    wrapped_args.push(profile);
    wrapped_args.push(program.to_string_lossy().into_owned());
    wrapped_args.extend(args.iter().cloned());

    Ok(WrappedCommand {
        program: bin,
        args: wrapped_args,
        env: confinement.env.clone(),
        cwd: canonicalize_best_effort(&confinement.tree),
        backend: SandboxBackend::Seatbelt,
        cleanup_markers: Vec::new(),
    })
}

fn escape_scheme(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn renders_localhost_port_rule_and_protected_ancestors() {
        let conf = Confinement {
            tree: PathBuf::from("/tmp/work"),
            writable: vec![PathBuf::from("/tmp/work")],
            protected: vec![PathBuf::from("/tmp/work/.yunta/config.yaml")],
            unreadable: vec![PathBuf::from("/Users/alice")],
            readable: vec![PathBuf::from("/Users/alice/.cargo")],
            network: Network::Proxy(ProxyEndpoint::LoopbackTcp {
                port: 43210,
                token: "tok".to_string(),
            }),
            sockets: vec![PathBuf::from("/tmp/s/run.sock")],
            env_endpoints: vec![],
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: false,
            external: false,
            helper_binary: None,
        };
        let profile = render_profile(&conf);
        assert!(profile.contains("(allow network-outbound (remote ip \"localhost:43210\"))"));
        assert!(!profile.contains("127.0.0.1:43210"));
        assert!(profile.contains("(deny file-write* (literal \""));
        assert!(profile.contains("(deny file-read-data (subpath \""));
        assert!(profile.contains("(allow file-read-data (subpath \""));
    }

    #[test]
    fn default_home_yunta_data_layout_keeps_worktree_session_and_knowledge_readable_while_hiding_nested_credentials(
    ) {
        let home = PathBuf::from("/Users/alice");
        let yunta_dir = home.join(".yunta");
        let data_dir = yunta_dir.join("data");
        let tree = data_dir.join("worktrees/proj/run-1");
        let session = data_dir.join("r/run-1/s/1");
        let knowledge_ro = data_dir.join("runs/run-1/ro");
        let cargo_dir = home.join(".cargo");
        let cargo_creds = cargo_dir.join("credentials.toml");
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), session.clone()],
            protected: Vec::new(),
            unreadable: vec![
                home.clone(),
                yunta_dir.clone(),
                data_dir.clone(),
                cargo_creds.clone(),
            ],
            readable: vec![
                tree.clone(),
                session.clone(),
                knowledge_ro.clone(),
                cargo_dir.clone(),
            ],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: false,
            external: false,
            helper_binary: None,
        };
        let profile = render_profile(&conf);
        let deny_yunta = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.yunta\"))")
            .expect("yunta deny");
        let deny_data = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.yunta/data\"))")
            .expect("data deny");
        let allow_tree = profile
            .rfind(
                "(allow file-read-data (subpath \"/Users/alice/.yunta/data/worktrees/proj/run-1\"))",
            )
            .expect("tree allow");
        let allow_session = profile
            .rfind("(allow file-read-data (subpath \"/Users/alice/.yunta/data/r/run-1/s/1\"))")
            .expect("session allow");
        let allow_ro = profile
            .rfind("(allow file-read-data (subpath \"/Users/alice/.yunta/data/runs/run-1/ro\"))")
            .expect("knowledge allow");
        assert!(allow_tree > deny_yunta && allow_tree > deny_data);
        assert!(allow_session > deny_yunta && allow_session > deny_data);
        assert!(allow_ro > deny_yunta && allow_ro > deny_data);

        let allow_cargo = profile
            .find("(allow file-read-data (subpath \"/Users/alice/.cargo\"))")
            .expect("cargo allow");
        let deny_cargo_creds = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.cargo/credentials.toml\"))")
            .expect("cargo credentials deny");
        assert!(
            deny_cargo_creds > allow_cargo,
            "nested credential file inside readable toolchain dir must be denied last"
        );
    }
}
