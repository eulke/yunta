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
    let is_specific_deny_over_readable = |u: &Path| {
        canon_readable.iter().any(|r| r.starts_with(u))
            && canon_unreadable
                .iter()
                .any(|outer| u != outer && u.starts_with(outer))
    };
    let must_reapply_last = |u: &Path| is_nested_in_allowed(u) || is_specific_deny_over_readable(u);

    for u in &canon_unreadable {
        if !must_reapply_last(u) {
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
        .filter(|u| must_reapply_last(u))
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
    fn specific_unreadable_credential_dir_beats_nested_readable_child() {
        let conf = Confinement {
            tree: PathBuf::from("/tmp/work"),
            writable: vec![PathBuf::from("/tmp/work")],
            protected: Vec::new(),
            unreadable: vec![
                PathBuf::from("/Users/alice"),
                PathBuf::from("/Users/alice/.ssh"),
            ],
            readable: vec![
                PathBuf::from("/Users/alice/.cargo"),
                PathBuf::from("/Users/alice/.ssh/id_rsa"),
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
        let allow_key = profile
            .find("(allow file-read-data (subpath \"/Users/alice/.ssh/id_rsa\"))")
            .expect("key allow rule");
        let deny_ssh = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.ssh\"))")
            .expect("ssh deny rule");
        assert!(
            deny_ssh > allow_key,
            "specific credential deny must appear after child allow under last-match-wins:\n{profile}"
        );
    }
}
