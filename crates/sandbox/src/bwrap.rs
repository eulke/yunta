//! Linux bubblewrap (`bwrap`) confinement backend.
//!
//! Enforces filesystem writes (`--ro-bind / /` + `--bind` writable + pinned
//! ancestor `--bind` + `--ro-bind` protected), private-home reads (`--tmpfs`
//! over unreadable roots with `--ro-bind` readable paths on top), network
//! isolation (`--unshare-net` + proxy Unix socket bridged via `yunta sandbox-helper`),
//! socket covers (`--tmpfs` over `/run`, `/tmp`, `/var/tmp`, `/dev/shm`), and
//! PID namespace teardown (`--unshare-pid`, `--die-with-parent`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::confinement::{
    canonicalize_best_effort, intermediate_ancestors, Confinement, Network, ProxyEndpoint,
    SandboxBackend, SandboxError, WrappedCommand,
};

/// Strategy for mounting `/dev` and `/proc` selected once by [`crate::probe::probe_bwrap_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevProcMode {
    /// Mounts fresh `--dev /dev` (with `/dev/pts`) and `--proc /proc`.
    FreshDevProc,
    /// Falls back to `--dev-bind /dev /dev` (for SELinux policies that block fresh `/proc`).
    BindHostDev,
}

/// Builds a `bwrap` command wrapping `(program, args)` under `confinement`.
pub fn wrap(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
    mode: DevProcMode,
) -> Result<WrappedCommand, SandboxError> {
    let bwrap_bin = find_bwrap().ok_or_else(|| SandboxError::Unavailable {
        backend: "bubblewrap",
        reason: "`bwrap` was not found on PATH".to_string(),
        remediation: "install the `bubblewrap` package from your distribution".to_string(),
    })?;
    wrap_with_bin(confinement, program, args, mode, bwrap_bin)
}

/// Wraps `(program, args)` in the given `bwrap_bin` executable path with explicit [`DevProcMode`].
pub fn wrap_with_bin(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
    mode: DevProcMode,
    bwrap_bin: PathBuf,
) -> Result<WrappedCommand, SandboxError> {
    let mut bwrap_args: Vec<String> = vec![
        "--unshare-user".to_string(),
        "--unshare-pid".to_string(),
        "--unshare-net".to_string(),
        "--die-with-parent".to_string(),
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
    ];

    match mode {
        DevProcMode::FreshDevProc => {
            bwrap_args.extend(["--dev".to_string(), "/dev".to_string()]);
            bwrap_args.extend(["--proc".to_string(), "/proc".to_string()]);
        }
        DevProcMode::BindHostDev => {
            bwrap_args.extend([
                "--dev-bind".to_string(),
                "/dev".to_string(),
                "/dev".to_string(),
            ]);
        }
    }

    // Cover standard shared socket directories so late-born host sockets stay unreachable.
    for covered in ["/run", "/tmp", "/var/tmp", "/dev/shm"] {
        if Path::new(covered).is_dir() {
            bwrap_args.extend(["--tmpfs".to_string(), covered.to_string()]);
        }
    }

    // Cover broad unreadable roots first, then mount `tree`, `readable`, and `writable`,
    // and finally overlay nested `unreadable` paths (sorted shallowest-first) so deeper
    // `read.deny` / `loads: run` denies always shadow enclosing mounts.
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

    for canon in &canon_unreadable {
        if !is_nested_in_allowed(canon) {
            if canon.is_dir() {
                bwrap_args.extend(["--tmpfs".to_string(), path_str(canon)]);
            } else if canon.is_file() {
                bwrap_args.extend([
                    "--ro-bind".to_string(),
                    "/dev/null".to_string(),
                    path_str(canon),
                ]);
            }
        }
    }

    // Mount `tree` read-only first so read-only steps can always read the checkout even if it
    // lives under `/tmp` or `$HOME`, then mount explicitly readable paths on top.
    if canon_tree.exists() {
        bwrap_args.extend([
            "--ro-bind".to_string(),
            path_str(&canon_tree),
            path_str(&canon_tree),
        ]);
    }
    for r in &canon_readable {
        if r.exists() {
            bwrap_args.extend(["--ro-bind".to_string(), path_str(r), path_str(r)]);
        }
    }

    // Bind writable paths (sorted shallowest first).
    let mut writable_sorted = canon_writable.clone();
    writable_sorted.sort_by_key(|p| p.components().count());
    for w in &writable_sorted {
        if w.exists() {
            bwrap_args.extend(["--bind".to_string(), path_str(w), path_str(w)]);
        }
    }

    // Pin intermediate ancestors of protected paths, then bind protected paths read-only.
    // For absent protected paths inside a writable directory, create a `000` marker file
    // so shell commands inside the box cannot create them.
    let mut pinned_ancestors: BTreeSet<PathBuf> = BTreeSet::new();
    let mut cleanup_markers = Vec::new();
    for p in &confinement.protected {
        let canon = canonicalize_best_effort(p);
        for w in &writable_sorted {
            for anc in intermediate_ancestors(w, &canon) {
                if anc.is_dir() {
                    pinned_ancestors.insert(anc);
                }
            }
        }
    }
    let mut ancestors_vec: Vec<PathBuf> = pinned_ancestors.into_iter().collect();
    ancestors_vec.sort_by_key(|p| p.components().count());
    for anc in ancestors_vec {
        bwrap_args.extend(["--bind".to_string(), path_str(&anc), path_str(&anc)]);
    }

    for p in &confinement.protected {
        let canon = canonicalize_best_effort(p);
        let can_create_marker = canon.parent().is_some_and(|parent| parent.is_dir())
            && writable_sorted.iter().any(|w| canon.starts_with(w));
        match prepare_protected_mount(&canon, can_create_marker) {
            ProtectedMountState::ExistingRealFile => {
                bwrap_args.extend(["--ro-bind".to_string(), path_str(&canon), path_str(&canon)]);
            }
            ProtectedMountState::MarkerAcquired => {
                cleanup_markers.push(canon.clone());
                bwrap_args.extend(["--ro-bind".to_string(), path_str(&canon), path_str(&canon)]);
            }
            ProtectedMountState::Skip => {}
        }
    }

    // Re-apply nested unreadable paths LAST (after readable, writable, pinned ancestors, and
    // protected `--ro-bind` mounts) so deeper `read.deny` / `loads: run` denies always shadow
    // enclosing and overlapping protected mounts.
    let mut nested_unreadable: Vec<&PathBuf> = canon_unreadable
        .iter()
        .filter(|u| is_nested_in_allowed(u))
        .collect();
    nested_unreadable.sort_by_key(|p| p.components().count());
    for canon in nested_unreadable {
        if canon.is_dir() {
            bwrap_args.extend(["--tmpfs".to_string(), path_str(canon)]);
        } else if canon.is_file() {
            bwrap_args.extend([
                "--ro-bind".to_string(),
                "/dev/null".to_string(),
                path_str(canon),
            ]);
        }
    }

    // Mount explicitly permitted Unix sockets (session socket, env sockets, Linux proxy socket).
    let mut all_sockets: Vec<PathBuf> = confinement.sockets.clone();
    for ep in &confinement.env_endpoints {
        all_sockets.push(ep.socket_path.clone());
    }
    if let Network::Proxy(ProxyEndpoint::UnixSocket { socket_path, .. }) = &confinement.network {
        all_sockets.push(socket_path.clone());
    }
    for sock in all_sockets {
        let canon = canonicalize_best_effort(&sock);
        if canon.exists() {
            bwrap_args.extend(["--bind".to_string(), path_str(&canon), path_str(&canon)]);
        }
    }

    // Bind absolute executable binaries read-only if they live under a covered directory
    // (such as `$HOME` or `/tmp`), so test doubles and `yunta` execute without exposing `$HOME`.
    for extra_bin in [Some(program), confinement.helper_binary.as_deref()]
        .into_iter()
        .flatten()
    {
        if extra_bin.is_absolute() && extra_bin.exists() {
            let canon = canonicalize_best_effort(extra_bin);
            let already_covered = canon_writable.iter().any(|w| canon.starts_with(w))
                || canon_readable.iter().any(|r| canon.starts_with(r));
            if !already_covered {
                bwrap_args.extend(["--ro-bind".to_string(), path_str(&canon), path_str(&canon)]);
            }
        }
    }

    // Clean environment passed strictly via `--clearenv` + `--setenv`.
    bwrap_args.push("--clearenv".to_string());
    for (k, v) in &confinement.env {
        bwrap_args.extend(["--setenv".to_string(), k.clone(), v.clone()]);
    }

    bwrap_args.extend(["--chdir".to_string(), path_str(&canon_tree)]);
    bwrap_args.push("--".to_string());

    // When proxying over a Unix socket or exposing ephemeral environment sockets inside
    // `--unshare-net`, interpose `yunta sandbox-helper`.
    let proxy_unix = match &confinement.network {
        Network::Proxy(ProxyEndpoint::UnixSocket { socket_path, token }) => {
            Some((socket_path, token))
        }
        _ => None,
    };
    if !confinement.env_endpoints.is_empty() && confinement.helper_binary.is_none() {
        return Err(SandboxError::Unavailable {
            backend: "bwrap",
            reason: "ephemeral environment endpoints inside `--unshare-net` require `sandbox-helper`"
                .to_string(),
            remediation: "ensure the `yunta` binary is resolvable as `helper_binary` before running confined environment commands".to_string(),
        });
    }
    if let Some(helper_bin) = &confinement.helper_binary {
        if proxy_unix.is_some() || !confinement.env_endpoints.is_empty() {
            bwrap_args.push(path_str(helper_bin));
            bwrap_args.push("sandbox-helper".to_string());
            if let Some((socket_path, token)) = proxy_unix {
                let canon_sock = canonicalize_best_effort(socket_path);
                bwrap_args.push("--proxy-socket".to_string());
                bwrap_args.push(path_str(&canon_sock));
                bwrap_args.push("--proxy-token".to_string());
                bwrap_args.push(token.clone());
            }
            for ep in &confinement.env_endpoints {
                let canon_sock = canonicalize_best_effort(&ep.socket_path);
                bwrap_args.push("--env-endpoint".to_string());
                bwrap_args.push(format!("{}={}", ep.service, path_str(&canon_sock)));
            }
            bwrap_args.push("--".to_string());
        }
    }

    bwrap_args.push(path_str(program));
    bwrap_args.extend(args.iter().cloned());

    // Never pass untrusted `confinement.env` (e.g. `LD_PRELOAD`) to the unconfined `/usr/bin/bwrap`
    // launcher process; sandboxed variables are injected strictly inside the namespace via
    // `--clearenv --setenv`. Preserve only `YUNTA_SESSION` for host process-watchdog tracking.
    let mut outer_env = BTreeMap::new();
    if let Some(mark) = confinement.env.get("YUNTA_SESSION") {
        outer_env.insert("YUNTA_SESSION".to_string(), mark.clone());
    }

    Ok(WrappedCommand {
        program: bwrap_bin,
        args: bwrap_args,
        env: outer_env,
        cwd: canon_tree,
        backend: SandboxBackend::Bubblewrap,
        cleanup_markers,
    })
}

/// Locates `bwrap` in standard system directories or `PATH`.
pub fn find_bwrap() -> Option<PathBuf> {
    for candidate in ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    which::which("bwrap").ok()
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

static ACTIVE_MARKERS: OnceLock<Mutex<BTreeMap<PathBuf, usize>>> = OnceLock::new();

fn marker_registry() -> &'static Mutex<BTreeMap<PathBuf, usize>> {
    ACTIVE_MARKERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

enum ProtectedMountState {
    ExistingRealFile,
    MarkerAcquired,
    Skip,
}

fn prepare_protected_mount(canon: &Path, can_create_marker: bool) -> ProtectedMountState {
    let Ok(mut reg) = marker_registry().lock() else {
        return if canon.exists() {
            ProtectedMountState::ExistingRealFile
        } else {
            ProtectedMountState::Skip
        };
    };
    if let Some(count) = reg.get_mut(canon) {
        *count = count.saturating_add(1);
        return ProtectedMountState::MarkerAcquired;
    }
    if canon.exists() {
        return ProtectedMountState::ExistingRealFile;
    }
    if can_create_marker && create_zero_mode_marker(canon).is_ok() {
        reg.insert(canon.to_path_buf(), 1);
        return ProtectedMountState::MarkerAcquired;
    }
    ProtectedMountState::Skip
}

/// Releases one box reference to a `000` protected-path marker, deleting the marker file
/// only once the last referencing box exits.
pub fn release_marker(path: &Path) {
    let should_remove = match marker_registry().lock() {
        Ok(mut reg) => match reg.get_mut(path) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            Some(_) => {
                reg.remove(path);
                true
            }
            None => false,
        },
        Err(_) => false,
    };
    if should_remove {
        // best-effort: remove temporary 000 marker file after the last sandbox exits.
        let _ = std::fs::remove_file(path);
    }
}

/// Returns repository-relative forward-slash paths of active `000` protected-path markers
/// currently held by live `bwrap` boxes inside `tree`.
pub fn active_markers_under(tree: &Path) -> BTreeSet<String> {
    let canon_tree = canonicalize_best_effort(tree);
    let mut out = BTreeSet::new();
    let Ok(reg) = marker_registry().lock() else {
        return out;
    };
    for path in reg.keys() {
        let rel = path
            .strip_prefix(&canon_tree)
            .or_else(|_| path.strip_prefix(tree));
        if let Ok(rel) = rel {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                out.insert(s);
            }
        }
    }
    out
}

#[cfg(unix)]
fn create_zero_mode_marker(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000))?;
    Ok(())
}

#[cfg(not(unix))]
fn create_zero_mode_marker(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confinement::ResourceLimits;
    use std::collections::BTreeMap;

    #[test]
    fn nested_unreadable_mounts_follow_overlapping_protected_mounts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let codex = tmp.path().join("home/.codex");
        let skills = codex.join("skills");
        let cfg = codex.join("config.toml");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&skills).expect("skills");
        std::fs::write(&cfg, "secret").expect("cfg");

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), codex.clone()],
            protected: vec![cfg.clone(), skills.clone()],
            unreadable: vec![tmp.path().join("home"), cfg.clone(), skills.clone()],
            readable: vec![codex.clone()],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            external: false,
            helper_binary: None,
        };

        // Call `wrap_with_bwrap_path` via direct arg builder when `bwrap` isn't installed on macOS.
        let bwrap_bin = PathBuf::from("/usr/bin/bwrap");
        let wrapped = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            bwrap_bin,
        )
        .expect("wrap");
        let canon_cfg = path_str(&canonicalize_best_effort(&cfg));
        let canon_skills = path_str(&canonicalize_best_effort(&skills));

        let prot_cfg_pos = wrapped
            .args
            .windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == canon_cfg && w[2] == canon_cfg)
            .expect("protected cfg ro-bind");
        let hide_cfg_pos = wrapped
            .args
            .windows(3)
            .rposition(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == canon_cfg)
            .expect("nested unreadable cfg /dev/null bind");
        assert!(
            hide_cfg_pos > prot_cfg_pos,
            "nested unreadable /dev/null mount must follow protected ro-bind: {:?}",
            wrapped.args
        );

        let prot_skills_pos = wrapped
            .args
            .windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == canon_skills && w[2] == canon_skills)
            .expect("protected skills ro-bind");
        let hide_skills_pos = wrapped
            .args
            .windows(2)
            .rposition(|w| w[0] == "--tmpfs" && w[1] == canon_skills)
            .expect("nested unreadable skills tmpfs");
        assert!(
            hide_skills_pos > prot_skills_pos,
            "nested unreadable tmpfs mount must follow protected ro-bind: {:?}",
            wrapped.args
        );
    }

    #[test]
    fn absent_protected_markers_are_refcounted_across_concurrent_boxes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        std::fs::create_dir_all(&tree).expect("tree");
        let absent = tree.join("AGENTS.md");
        assert!(!absent.exists());

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: vec![absent.clone()],
            unreadable: Vec::new(),
            readable: vec![tree.clone()],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            external: false,
            helper_binary: None,
        };

        let bwrap_bin = PathBuf::from("/usr/bin/bwrap");
        let w1 = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            bwrap_bin.clone(),
        )
        .expect("wrap 1");
        assert!(absent.exists(), "first box creates 000 marker");
        assert_eq!(w1.cleanup_markers.len(), 1);
        assert!(active_markers_under(&tree).contains("AGENTS.md"));

        let w2 = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            bwrap_bin,
        )
        .expect("wrap 2");
        assert_eq!(
            w2.cleanup_markers.len(),
            1,
            "second box must take a reference on the existing active marker"
        );

        // Releasing the first box must keep the marker alive for the second box.
        for m in &w1.cleanup_markers {
            release_marker(m);
        }
        assert!(
            absent.exists(),
            "marker must remain while second box holds it"
        );
        assert!(active_markers_under(&tree).contains("AGENTS.md"));

        // Releasing the last box deletes the marker and clears the registry.
        for m in &w2.cleanup_markers {
            release_marker(m);
        }
        assert!(
            !absent.exists(),
            "marker must be deleted when last box exits"
        );
        assert!(active_markers_under(&tree).is_empty());
    }

    #[test]
    fn wrap_with_bin_fails_closed_when_env_endpoints_present_without_helper_binary() {
        use crate::confinement::EnvEndpoint;

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let tree = tmp.path().join("tree");
        let sock = tmp.path().join("db.sock");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        std::fs::write(&sock, "").expect("touch sock");

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: vec![tree.clone()],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: vec![EnvEndpoint {
                service: "postgres".to_string(),
                socket_path: sock,
                loopback_port: Some(5432),
            }],
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            external: false,
            helper_binary: None,
        };

        let err = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect_err("env_endpoints without helper_binary must fail closed");
        assert!(
            matches!(
                err,
                SandboxError::Unavailable {
                    backend: "bwrap",
                    ..
                }
            ),
            "expected Unavailable(bwrap), got {err:?}"
        );
    }

    #[test]
    fn wrap_with_bin_keeps_outer_bwrap_env_minimal_and_preserves_default_home_data_dir_mounts() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let home = tmp.path().join("home");
        let yunta_dir = home.join(".yunta");
        let data_dir = yunta_dir.join("data");
        let tree = data_dir.join("worktrees/proj/run-1");
        let session = data_dir.join("r/run-1/s/1");
        let knowledge_ro = data_dir.join("runs/run-1/ro");
        let cargo_dir = home.join(".cargo");
        let cargo_creds = cargo_dir.join("credentials.toml");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        std::fs::create_dir_all(&session).expect("mkdir session");
        std::fs::create_dir_all(&knowledge_ro).expect("mkdir ro");
        std::fs::create_dir_all(&cargo_dir).expect("mkdir cargo");
        std::fs::write(&cargo_creds, "token = 'secret'").expect("write creds");

        let mut env = BTreeMap::new();
        env.insert("YUNTA_SESSION".to_string(), "sess-42".to_string());
        env.insert("LD_PRELOAD".to_string(), "./evil.so".to_string());
        env.insert("CUSTOM_VAR".to_string(), "inside-only".to_string());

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
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            external: false,
            helper_binary: None,
        };

        let wrapped = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("wrap_with_bin");

        assert_eq!(
            wrapped.env.get("YUNTA_SESSION").map(String::as_str),
            Some("sess-42")
        );
        assert!(
            !wrapped.env.contains_key("LD_PRELOAD"),
            "outer bwrap env must never carry LD_PRELOAD"
        );
        assert!(
            !wrapped.env.contains_key("CUSTOM_VAR"),
            "outer bwrap env must not inherit arbitrary inner session variables"
        );

        let canon_yunta = canonicalize_best_effort(&yunta_dir);
        let canon_data = canonicalize_best_effort(&data_dir);
        let canon_tree = canonicalize_best_effort(&tree);
        let canon_session = canonicalize_best_effort(&session);
        let canon_ro = canonicalize_best_effort(&knowledge_ro);
        let canon_cargo = canonicalize_best_effort(&cargo_dir);
        let canon_creds = canonicalize_best_effort(&cargo_creds);

        let yunta_tmpfs_pos = wrapped
            .args
            .windows(2)
            .rposition(|w| w[0] == "--tmpfs" && w[1] == path_str(&canon_yunta))
            .expect("yunta tmpfs");
        let data_tmpfs_pos = wrapped
            .args
            .windows(2)
            .rposition(|w| w[0] == "--tmpfs" && w[1] == path_str(&canon_data))
            .expect("data tmpfs");
        let tree_bind_pos = wrapped
            .args
            .windows(3)
            .rposition(|w| w[0] == "--bind" && w[1] == path_str(&canon_tree))
            .expect("tree bind");
        let session_bind_pos = wrapped
            .args
            .windows(3)
            .rposition(|w| w[0] == "--bind" && w[1] == path_str(&canon_session))
            .expect("session bind");
        let ro_bind_pos = wrapped
            .args
            .windows(3)
            .rposition(|w| w[0] == "--ro-bind" && w[1] == path_str(&canon_ro))
            .expect("knowledge ro-bind");
        assert!(tree_bind_pos > yunta_tmpfs_pos && tree_bind_pos > data_tmpfs_pos);
        assert!(session_bind_pos > yunta_tmpfs_pos && session_bind_pos > data_tmpfs_pos);
        assert!(ro_bind_pos > yunta_tmpfs_pos && ro_bind_pos > data_tmpfs_pos);

        let cargo_bind_pos = wrapped
            .args
            .windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == path_str(&canon_cargo))
            .expect("cargo ro-bind");
        let creds_mask_pos = wrapped
            .args
            .windows(3)
            .rposition(|w| {
                w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == path_str(&canon_creds)
            })
            .expect("cargo credentials mask");
        assert!(
            creds_mask_pos > cargo_bind_pos,
            "nested credential file inside readable toolchain dir must be masked after --ro-bind"
        );
    }
}
