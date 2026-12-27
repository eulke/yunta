//! Linux bubblewrap (`bwrap`) confinement backend.
//!
//! Enforces filesystem writes (`--ro-bind / /` + `--bind` writable + pinned
//! ancestor `--bind` of what is protected or hidden + `--ro-bind` protected), private-home reads (`--tmpfs`
//! over unreadable roots with `--ro-bind` readable paths on top, and a layer over the person's
//! folders that takes what the tools write), network
//! isolation (`--unshare-net` + proxy Unix socket bridged via `yunta sandbox-helper`),
//! socket covers (`--tmpfs` over `/run`, `/tmp`, `/var/tmp`, `/dev/shm`, and what `sockets` finds
//! elsewhere), the calls to the kernel that go around that network (`seccomp`), and
//! PID namespace teardown (`--unshare-pid`, `--die-with-parent`).
//!
//! One predicate says when a box needs `yunta sandbox-helper`: environment endpoints, pinned
//! loopback endpoints, or a proxy on a Unix socket. Such a box with no `helper_binary` is
//! refused with what needed the helper, because built without it the box would run with no
//! proxy and no forward, and nothing would say why.
//!
//! It refuses a non-empty `replaceable` with a typed error, and
//! `SandboxBackend::replaces_files` says so before launching. A rename over a
//! bind-mounted file fails with `EBUSY`, and neither mount rules nor Landlock match
//! names, so the only way to let the rename land would be to open the target's whole
//! directory: the process could then plant files the person's own CLI loads later.
//! A caller grants such a file as writable instead: the process can then change it only in place.
//! Writable and readable entries are literal paths for the same reason; only
//! `unreadable` takes a leaf glob, expanded against the directory at wrap time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::confinement::{
    canonicalize_best_effort, intermediate_ancestors, leaf_glob_matches,
    open_nofollow_regular_file, verify_declared_paths, verify_no_nested_writable_link,
    verify_no_protected_link_in_writable_dir, verify_no_protected_symlink_escapes, Confinement,
    Network, ProxyEndpoint, SandboxError, WrappedCommand,
};
use yunta_domain::launch::SandboxBackend;

#[cfg(any(target_os = "linux", test))]
mod seccomp;
mod sockets;

#[cfg(target_os = "linux")]
pub(crate) use seccomp::OpenFilter;

/// Where programs keep the sockets that others reach them by. A box has these folders empty, so
/// it does not meet the ones that open later either.
const FOLDERS_OF_SOCKETS: [&str; 4] = ["/run", "/tmp", "/var/tmp", "/dev/shm"];

/// Strategy for mounting `/dev` and `/proc` selected once by [`crate::probe::probe_bwrap_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevProcMode {
    /// Mounts fresh `--dev /dev` (with `/dev/pts`) and `--proc /proc`.
    FreshDevProc,
    /// Falls back to `--dev-bind /dev /dev` (for SELinux policies that block fresh `/proc`).
    BindHostDev,
}

/// What of `confinement` reaches the host from inside `--unshare-net` only through
/// `yunta sandbox-helper`, in the words a refusal names it with. Empty when the box needs no
/// helper.
fn helper_needs(confinement: &Confinement) -> Vec<&'static str> {
    let mut needs = Vec::new();
    if !confinement.env_endpoints.is_empty() {
        needs.push("ephemeral environment endpoints");
    }
    if !confinement.pinned_loopback.is_empty() {
        needs.push("pinned loopback endpoints");
    }
    if matches!(
        confinement.network,
        Network::Proxy(ProxyEndpoint::UnixSocket { .. })
    ) {
        needs.push("the egress proxy's Unix socket");
    }
    needs
}

fn needs_helper(confinement: &Confinement) -> bool {
    !helper_needs(confinement).is_empty()
}

/// Bubblewrap encodes a signal as 128 plus its Linux number. The network
/// helper also reserves a status for failure to obtain a child exit code.
pub fn command_exit_code(confinement: &Confinement, status: Option<i32>) -> Option<i32> {
    match status {
        Some(129..=192) => None,
        Some(code)
            if code == i32::from(crate::helper::HELPER_UNAVAILABLE)
                && needs_helper(confinement) =>
        {
            None
        }
        code => code,
    }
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
    verify_no_protected_symlink_escapes(confinement)?;
    verify_declared_paths(confinement)?;
    verify_no_nested_writable_link(&confinement.writable)?;
    if let Some(file) = confinement.replaceable.first() {
        return Err(SandboxError::ReplaceableFileUnsupported {
            backend: "bubblewrap",
            target: file.target.clone(),
        });
    }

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

    for covered in FOLDERS_OF_SOCKETS {
        if Path::new(covered).is_dir() {
            bwrap_args.extend(["--tmpfs".to_string(), covered.to_string()]);
        }
    }

    // Order all filesystem mounts strictly by canonical path depth (shallowest first) so
    // deeper session roots (`tree`, `session_dir`, `knowledge_ro`) always mount on top of
    // enclosing `--tmpfs` masks (even when `read.allow` opens `~`), while deeper `unreadable`
    // denies (`read.deny`, credentials, `loads: run`) always shadow enclosing mounts and
    // overlapping protected binds at equal depth.
    let canon_tree = canonicalize_best_effort(&confinement.tree);
    let canon_session_dir = confinement
        .session_dir
        .as_deref()
        .map(canonicalize_best_effort);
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
    let mut canon_unreadable: Vec<PathBuf> = Vec::new();
    for u in &confinement.unreadable {
        if is_wildcard_path(u) {
            canon_unreadable.extend(expand_unreadable_leaf_glob(u));
        } else {
            canon_unreadable.push(canonicalize_best_effort(u));
        }
    }
    let existing_writable_dirs: Vec<PathBuf> = canon_writable
        .iter()
        .filter(|w| {
            std::fs::symlink_metadata(w)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        })
        .cloned()
        .collect();

    #[derive(Clone, PartialEq, Eq)]
    enum MountOp {
        Readable(PathBuf),
        /// A folder of the person, with a layer over it that takes what the tools write.
        Layered(PathBuf),
        /// An empty folder over one of the person's that has no layer and that its tool needs to
        /// write in.
        Emptied(PathBuf),
        Writable(PathBuf),
        PinnedAncestor(PathBuf),
        ProtectedExisting(PathBuf),
        ProtectedPlaceholder {
            placeholder: PathBuf,
            target: PathBuf,
        },
        UnreadableDir(PathBuf),
        UnreadableFile(PathBuf),
        ReadonlyOverlay {
            source: PathBuf,
            target: PathBuf,
        },
    }

    impl MountOp {
        fn target(&self) -> &Path {
            match self {
                Self::Readable(p)
                | Self::Layered(p)
                | Self::Emptied(p)
                | Self::Writable(p)
                | Self::PinnedAncestor(p)
                | Self::ProtectedExisting(p)
                | Self::UnreadableDir(p)
                | Self::UnreadableFile(p) => p,
                Self::ProtectedPlaceholder { target, .. }
                | Self::ReadonlyOverlay { target, .. } => target,
            }
        }

        fn priority(&self) -> u8 {
            match self {
                Self::Readable(_) | Self::Layered(_) => 0,
                Self::Writable(_) | Self::Emptied(_) => 1,
                Self::PinnedAncestor(_) => 2,
                Self::ProtectedExisting(_) | Self::ProtectedPlaceholder { .. } => 3,
                Self::UnreadableDir(_) | Self::UnreadableFile(_) => 4,
                Self::ReadonlyOverlay { .. } => 5,
            }
        }
    }

    let mut ops: Vec<MountOp> = Vec::new();
    let mut rollback_guard = MarkerRollbackGuard::new();

    if canon_tree.exists() {
        ops.push(MountOp::Readable(canon_tree.clone()));
    }
    if let Some(ref sd) = canon_session_dir {
        if sd.exists() {
            ops.push(MountOp::Readable(sd.clone()));
        }
    }
    let (mut layered, mut emptied) = (Vec::new(), Vec::new());
    if let Some(home) = &confinement.tools_home {
        layered = home
            .shown
            .iter()
            .map(|place| canonicalize_best_effort(&home.person.join(place)))
            .filter(|folder| folder.is_dir() && crate::probe::takes_a_layer(&bwrap_bin, folder))
            .collect();
        emptied = home
            .emptied()
            .map(|folder| canonicalize_best_effort(&folder))
            .filter(|folder| {
                folder.is_dir() && !layered.iter().any(|layer| folder.starts_with(layer))
            })
            .collect();
    }
    for r in &canon_readable {
        if !r.exists() || emptied.contains(r) {
            continue;
        }
        // Skip redundant deeper read-only binds inside an enclosing writable root (unless an
        // unreadable mount sits in between), so deeper readable paths inside a writable root
        // stay writable rather than turning read-only.
        let covered_writable = canon_writable.iter().chain(&layered).any(|w| {
            r.starts_with(w)
                && r != w
                && !canon_unreadable
                    .iter()
                    .any(|u| r.starts_with(u) && u.starts_with(w) && u != w)
        });
        if covered_writable {
            continue;
        }
        ops.push(if layered.contains(r) {
            MountOp::Layered(r.clone())
        } else {
            MountOp::Readable(r.clone())
        });
    }
    ops.extend(emptied.into_iter().map(MountOp::Emptied));
    for w in &canon_writable {
        if w.exists() {
            ops.push(MountOp::Writable(w.clone()));
        }
    }

    // Bind existing protected paths strictly inside existing writable roots (paths outside
    // writable roots are already read-only under `--ro-bind / /`) and never punch a read
    // hole through a deeper existing `unreadable` mask. Sort shallowest-first so an absent
    // protected directory (`0555` empty dir placeholder) covers any nested absent descendants
    // cleanly without creating intermediate dirs under it. Placeholders and crash-recovery
    // manifests live strictly in daemon-private `confinement.marker_dir` (never in writable
    // `session_dir`), so confined processes cannot forge sweep manifests.
    let daemon_marker_dir = match confinement.marker_dir.as_deref() {
        Some(md) => Some(prepare_daemon_marker_dir(md, &existing_writable_dirs)?),
        None => None,
    };
    // Run the leaf-symlink refusal on every raw protected path before deduplicating canonical
    // entries so an alias symlink inside a writable root cannot hide behind a sibling entry.
    verify_no_protected_link_in_writable_dir(&confinement.writable, &confinement.protected)?;
    // Deduplicate canonical protected targets while merging directory markers (`tree/docs` +
    // `tree/docs/` -> single entry with `wants_dir = true`) so a single wrap pass never emits
    // conflicting file and directory placeholders for the same canonical path.
    let mut deduped_protected: BTreeMap<PathBuf, bool> = BTreeMap::new();
    for (canon, wants_dir) in confinement
        .protected
        .iter()
        .map(|p| (canonicalize_best_effort(p), is_absent_protected_dir(p)))
    {
        deduped_protected
            .entry(canon)
            .and_modify(|existing_dir| *existing_dir |= wants_dir)
            .or_insert(wants_dir);
    }
    let mut sorted_protected: Vec<(PathBuf, bool)> = deduped_protected.into_iter().collect();
    sorted_protected.sort_by(|a, b| {
        a.0.components()
            .count()
            .cmp(&b.0.components().count())
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut pinned_ancestors: BTreeSet<PathBuf> = BTreeSet::new();
    let mut protected_existing_dirs: Vec<PathBuf> = Vec::new();
    let mut absent_protected_dirs: Vec<PathBuf> = Vec::new();
    let mut ro_file_placeholders: BTreeMap<&str, PathBuf> = BTreeMap::new();
    let mut ro_dir_placeholder: Option<PathBuf> = None;
    for idx in 0..sorted_protected.len() {
        let Some((canon, explicit_wants_dir)) = sorted_protected.get(idx).cloned() else {
            continue;
        };
        let Some(enclosing_writable) = existing_writable_dirs
            .iter()
            .filter(|w| canon.starts_with(w) && canon != **w)
            .max_by_key(|w| w.components().count())
        else {
            continue;
        };
        if protected_existing_dirs
            .iter()
            .chain(absent_protected_dirs.iter())
            .any(|dir| {
                canon.starts_with(dir)
                    && canon != *dir
                    && !(enclosing_writable.starts_with(dir) && enclosing_writable != dir)
            })
        {
            // Already covered read-only by an enclosing protected directory (either an existing
            // `--ro-bind` directory or an empty `0555` directory placeholder) without a deeper
            // writable root re-opening writability in between; mounting a nested placeholder
            // inside an existing `--ro-bind` dir would fail with EROFS.
            continue;
        }
        let shadowed_by_unreadable = canon_unreadable.iter().any(|u| {
            u.is_dir()
                && u.starts_with(enclosing_writable)
                && u != enclosing_writable
                && canon.starts_with(u)
                && canon != *u
        });
        if shadowed_by_unreadable {
            continue;
        }
        let has_protected_descendant = sorted_protected
            .get(idx + 1..)
            .unwrap_or(&[])
            .iter()
            .any(|(later, _)| later.starts_with(&canon) && *later != canon);
        let wants_dir = explicit_wants_dir || has_protected_descendant;
        match classify_and_acquire_protected_target(&canon, wants_dir)? {
            ProtectedTargetState::Existing { is_dir } => {
                for anc in intermediate_ancestors(enclosing_writable, &canon) {
                    if std::fs::symlink_metadata(&anc)
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
                    {
                        pinned_ancestors.insert(anc);
                    }
                }
                if is_dir {
                    protected_existing_dirs.push(canon.clone());
                }
                ops.push(MountOp::ProtectedExisting(canon));
            }
            ProtectedTargetState::AbsentPlaceholder { is_dir } => {
                rollback_guard.markers.push(canon.clone());
                // Ensure missing intermediate ancestor dirs exist and are pinned atomically under
                // the marker registry so concurrent sessions share refcounts and cannot race on
                // `create_dir` or premature `remove_dir`.
                for anc in intermediate_ancestors(enclosing_writable, &canon) {
                    ensure_pinned_ancestor_dir(&anc, &mut rollback_guard)?;
                    pinned_ancestors.insert(anc);
                }
                let placeholder = if is_dir {
                    if ro_dir_placeholder.is_none() {
                        let ph = create_ephemeral_ro_dir_placeholder(
                            daemon_marker_dir.as_deref(),
                            &existing_writable_dirs,
                        )?;
                        register_absent_mountpoint(&ph, true);
                        rollback_guard.markers.push(ph.clone());
                        ro_dir_placeholder = Some(ph);
                    }
                    absent_protected_dirs.push(canon.clone());
                    ro_dir_placeholder.clone()
                } else {
                    let content = content_of_a_placeholder(&canon);
                    if !ro_file_placeholders.contains_key(content) {
                        let ph = create_ephemeral_ro_placeholder(
                            daemon_marker_dir.as_deref(),
                            &existing_writable_dirs,
                            content,
                        )?;
                        register_absent_mountpoint(&ph, false);
                        rollback_guard.markers.push(ph.clone());
                        ro_file_placeholders.insert(content, ph);
                    }
                    ro_file_placeholders.get(content).cloned()
                };
                if let Some(placeholder) = placeholder {
                    ops.push(MountOp::ProtectedPlaceholder {
                        placeholder,
                        target: canon,
                    });
                }
            }
        }
    }

    // Git tells about every file that is new to it, and in a box those would be the placeholders
    // too. The session has a file with what git leaves out, and the box finds them listed there.
    let absent = ops.iter().filter_map(|op| match op {
        MountOp::ProtectedPlaceholder { target, .. } => target.strip_prefix(&canon_tree).ok(),
        _ => None,
    });
    let left_out: String = absent.map(line_for_git).collect();
    let list = canon_session_dir
        .as_ref()
        .map(|dir| dir.join(crate::env::GIT_EXCLUDES))
        .filter(|list| std::fs::symlink_metadata(list).is_ok_and(|meta| meta.is_file()));
    if let Some(target) = list.filter(|_| !left_out.is_empty()) {
        let source = create_ephemeral_ro_placeholder(
            daemon_marker_dir.as_deref(),
            &existing_writable_dirs,
            &left_out,
        )?;
        register_absent_mountpoint(&source, false);
        rollback_guard.markers.push(source.clone());
        ops.push(MountOp::ReadonlyOverlay { source, target });
    }

    // Persist a crash-recovery marker manifest strictly inside daemon-private `marker_dir`
    // (never inside child-writable `session_dir`) when absent-path markers were allocated so
    // daemon restart can sweep empty leftover files/dirs after `SIGKILL`.
    if !rollback_guard.is_empty() {
        if let Some(ref md) = daemon_marker_dir {
            let manifest = write_marker_manifest(md, &rollback_guard.snapshot_for_manifest())?;
            register_absent_mountpoint(&manifest, false);
            rollback_guard.manifest = Some(manifest);
        }
    }

    // The directories above a hidden path inside a writable root stay in place too: moved with
    // one of them, the path would be in sight of the next box, whose mask is at the old name.
    // One that is itself inside a hidden directory is out of sight already, and a bind would
    // bring it back.
    for hidden in &canon_unreadable {
        let Some(root) = existing_writable_dirs
            .iter()
            .filter(|root| hidden.starts_with(root) && hidden != *root)
            .max_by_key(|root| root.components().count())
        else {
            continue;
        };
        let out_of_sight = canon_unreadable.iter().any(|dir| {
            hidden != dir && hidden.starts_with(dir) && dir != root && dir.starts_with(root)
        });
        if !out_of_sight && hidden.exists() {
            pinned_ancestors.extend(intermediate_ancestors(root, hidden));
        }
    }

    for anc in pinned_ancestors {
        ops.push(MountOp::PinnedAncestor(anc));
    }

    for u in &canon_unreadable {
        if u.is_dir() {
            ops.push(MountOp::UnreadableDir(u.clone()));
        } else if u.exists() {
            ops.push(MountOp::UnreadableFile(u.clone()));
        }
    }

    // The sockets of other programs that the mounts so far leave in sight, outside the folders
    // that the box writes.
    let named = named_places(confinement);
    let in_sight = |socket: &Path| {
        let innermost = ops
            .iter()
            .filter(|op| socket.starts_with(op.target()))
            .max_by_key(|op| (op.target().components().count(), op.priority()));
        match innermost {
            Some(MountOp::Readable(_) | MountOp::Layered(_) | MountOp::ProtectedExisting(_)) => {
                true
            }
            Some(_) => false,
            None => !FOLDERS_OF_SOCKETS
                .iter()
                .any(|folder| socket.starts_with(folder)),
        }
    };
    let of_others: BTreeSet<PathBuf> = sockets::open_on_this_machine()?
        .iter()
        .map(|socket| canonicalize_best_effort(socket))
        .filter(|socket| {
            let is_one = socket.exists() && !socket.is_file() && !socket.is_dir();
            is_one && !named.contains(socket) && in_sight(socket)
        })
        .collect();
    if let Some(socket) = of_others.first() {
        crate::probe::hides_a_socket(&bwrap_bin, socket)?;
    }
    ops.extend(of_others.into_iter().map(MountOp::UnreadableFile));

    for (source, target) in &confinement.readonly_file_overlays {
        let src_meta =
            std::fs::symlink_metadata(source).map_err(|err| SandboxError::Unavailable {
                backend: "bwrap",
                reason: format!(
                    "readonly overlay source `{}` cannot be inspected: {err}",
                    source.display()
                ),
                remediation: "ensure the session overlay file exists as a regular non-symlink file"
                    .to_string(),
            })?;
        if src_meta.file_type().is_symlink() || !src_meta.file_type().is_file() {
            return Err(SandboxError::Unavailable {
                backend: "bwrap",
                reason: format!(
                    "readonly overlay source `{}` must be a regular non-symlink file",
                    source.display()
                ),
                remediation: "provide a regular file inside the session directory for overlays"
                    .to_string(),
            });
        }
        let canon_source = std::fs::canonicalize(source).map_err(SandboxError::Io)?;
        let canon_target = canonicalize_best_effort(target);
        if let Ok(tmeta) = std::fs::symlink_metadata(&canon_target) {
            if tmeta.file_type().is_symlink() || tmeta.file_type().is_dir() {
                return Err(SandboxError::Unavailable {
                    backend: "bwrap",
                    reason: format!(
                        "readonly overlay target `{}` resolves to a symlink or directory",
                        canon_target.display()
                    ),
                    remediation: "overlay targets must be canonical non-directory file paths"
                        .to_string(),
                });
            }
        }
        ops.push(MountOp::ReadonlyOverlay {
            source: canon_source,
            target: canon_target,
        });
    }

    ops.sort_by(|a, b| {
        a.target()
            .components()
            .count()
            .cmp(&b.target().components().count())
            .then_with(|| a.priority().cmp(&b.priority()))
            .then_with(|| a.target().cmp(b.target()))
    });
    ops.dedup();

    for op in ops {
        match op {
            MountOp::Readable(p) | MountOp::ProtectedExisting(p) => {
                bwrap_args.extend(["--ro-bind".to_string(), path_str(&p), path_str(&p)]);
            }
            MountOp::Layered(p) => {
                bwrap_args.extend([
                    "--overlay-src".to_string(),
                    path_str(&p),
                    "--tmp-overlay".to_string(),
                    path_str(&p),
                ]);
            }
            MountOp::Writable(p) | MountOp::PinnedAncestor(p) => {
                bwrap_args.extend(["--bind".to_string(), path_str(&p), path_str(&p)]);
            }
            MountOp::ProtectedPlaceholder {
                placeholder,
                target,
            } => {
                bwrap_args.extend([
                    "--ro-bind".to_string(),
                    path_str(&placeholder),
                    path_str(&target),
                ]);
            }
            MountOp::Emptied(p) | MountOp::UnreadableDir(p) => {
                bwrap_args.extend(["--tmpfs".to_string(), path_str(&p)]);
            }
            MountOp::UnreadableFile(p) => {
                bwrap_args.extend([
                    "--ro-bind".to_string(),
                    "/dev/null".to_string(),
                    path_str(&p),
                ]);
            }
            MountOp::ReadonlyOverlay { source, target } => {
                bwrap_args.extend([
                    "--ro-bind".to_string(),
                    path_str(&source),
                    path_str(&target),
                ]);
            }
        }
    }

    // Validate pinned loopback endpoints up front (fail closed if missing helper or socket).
    let mut pinned_forwards: Vec<(u16, PathBuf)> =
        Vec::with_capacity(confinement.pinned_loopback.len());
    for ep in &confinement.pinned_loopback {
        if ep.port == 0 {
            return Err(SandboxError::Unavailable {
                backend: "bwrap",
                reason: "pinned loopback gateway port must be in 1..=65535".to_string(),
                remediation: "configure a valid loopback gateway port".to_string(),
            });
        }
        let Some(ref sock) = ep.socket_path else {
            return Err(SandboxError::Unavailable {
                backend: "bwrap",
                reason: format!(
                    "pinned loopback port {} inside `--unshare-net` requires a host LoopbackBridge socket",
                    ep.port
                ),
                remediation: "bind a host LoopbackBridge socket before launching Linux bwrap"
                    .to_string(),
            });
        };
        let canon = canonicalize_best_effort(sock);
        if !canon.exists() {
            return Err(SandboxError::Unavailable {
                backend: "bwrap",
                reason: format!(
                    "pinned loopback bridge socket `{}` does not exist on disk",
                    canon.display()
                ),
                remediation: "ensure the host LoopbackBridge stays active until the session closes"
                    .to_string(),
            });
        }
        pinned_forwards.push((ep.port, canon));
    }

    for place in named.iter().filter(|place| place.exists()) {
        let mount = if is_a_device(place) {
            "--dev-bind"
        } else {
            "--bind"
        };
        bwrap_args.extend([mount.to_string(), path_str(place), path_str(place)]);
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
    let needs = helper_needs(confinement);
    if !needs.is_empty() {
        let Some(helper_bin) = &confinement.helper_binary else {
            return Err(SandboxError::Unavailable {
                backend: "bwrap",
                reason: format!(
                    "the box names no `helper_binary`, and only `yunta sandbox-helper` carries {} inside `--unshare-net`",
                    needs.join(", ")
                ),
                remediation: "ensure the `yunta` binary is resolvable as `helper_binary` before running confined commands".to_string(),
            });
        };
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
        for (port, canon_sock) in &pinned_forwards {
            bwrap_args.push("--loopback-forward".to_string());
            bwrap_args.push(format!("{port}={}", path_str(canon_sock)));
        }
        bwrap_args.push("--".to_string());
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

    let cleanup_markers = rollback_guard.into_cleanup_markers();

    Ok(WrappedCommand {
        belongings: Vec::new(),
        program: bwrap_bin,
        args: bwrap_args,
        env: outer_env,
        cwd: canon_tree,
        backend: SandboxBackend::Bubblewrap,
        cleanup_markers,
    })
}

/// What the box is given by name: the sockets of its session, of the services around it and of
/// its proxy, and the sockets and devices that a person lets it use.
fn named_places(confinement: &Confinement) -> BTreeSet<PathBuf> {
    let of_services = confinement.env_endpoints.iter().map(|ep| &ep.socket_path);
    let of_ports = confinement
        .pinned_loopback
        .iter()
        .flat_map(|ep| &ep.socket_path);
    let of_the_proxy = match &confinement.network {
        Network::Proxy(ProxyEndpoint::UnixSocket { socket_path, .. }) => Some(socket_path),
        _ => None,
    };
    confinement
        .sockets
        .iter()
        .chain(of_services)
        .chain(of_ports)
        .chain(of_the_proxy)
        .map(|socket| canonicalize_best_effort(socket))
        .chain(confinement.system_paths())
        .collect()
}

/// Whether `path` is a device, which works only in a mount that says so.
fn is_a_device(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|meta| {
        let kind = meta.file_type();
        kind.is_char_device() || kind.is_block_device()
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

fn is_wildcard_path(p: &Path) -> bool {
    p.to_string_lossy().contains('*')
}

/// Expands a leaf-glob `unreadable` entry (for example `~/.config/*.key`) against the
/// canonical parent directory at wrap time so Linux `bwrap` enforces leaf-glob `read.deny`
/// entries alongside macOS Seatbelt.
fn expand_unreadable_leaf_glob(pattern: &Path) -> Vec<PathBuf> {
    let Some(parent) = pattern.parent() else {
        return Vec::new();
    };
    let Some(leaf_pat) = pattern.file_name().and_then(std::ffi::OsStr::to_str) else {
        return Vec::new();
    };
    if parent.to_string_lossy().contains('*') || !leaf_pat.contains('*') {
        return Vec::new();
    }
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&canon_parent) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(name_str) = name.to_str() {
            if leaf_glob_matches(leaf_pat, name_str) {
                matched.push(canon_parent.join(name));
            }
        }
    }
    matched.sort();
    matched
}

/// Whether an absent protected path is kept read-only as a directory rather than a file: its
/// caller says so with a trailing separator, which the provider catalog's directory entries and
/// a workflow's `dir/` patterns carry. `.git` and `.yunta` are the tree's own directories.
fn is_absent_protected_dir(raw: &Path) -> bool {
    let s = raw.to_string_lossy();
    if s.ends_with('/') || s.ends_with(std::path::MAIN_SEPARATOR) {
        return true;
    }
    let Some(name) = raw.file_name().and_then(std::ffi::OsStr::to_str) else {
        return false;
    };
    matches!(name, ".git" | ".yunta")
}

/// Subdirectory under `<data_dir>` reserved exclusively for daemon-owned Linux `bwrap`
/// ephemeral read-only placeholders and crash-recovery marker manifests.
pub const BWRAP_MARKERS_DIR_NAME: &str = "bwrap-markers";
const MARKER_MANIFEST_PREFIX: &str = ".yunta-bwrap-markers-";
/// Maximum manifest size (`1 MiB`) read by [`sweep_stale_markers`] to bound daemon startup memory.
const MAX_MARKER_MANIFEST_BYTES: u64 = 1024 * 1024;

struct MarkerRollbackGuard {
    markers: Vec<PathBuf>,
    created_ancestors: Vec<PathBuf>,
    manifest: Option<PathBuf>,
    armed: bool,
}

impl MarkerRollbackGuard {
    fn new() -> Self {
        Self {
            markers: Vec::new(),
            created_ancestors: Vec::new(),
            manifest: None,
            armed: true,
        }
    }

    fn is_empty(&self) -> bool {
        self.markers.is_empty() && self.created_ancestors.is_empty()
    }

    fn snapshot_for_manifest(&self) -> Vec<PathBuf> {
        let mut out = self.markers.clone();
        let mut ancestors = self.created_ancestors.clone();
        ancestors.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        out.extend(ancestors);
        out
    }

    fn into_cleanup_markers(mut self) -> Vec<PathBuf> {
        self.armed = false;
        self.created_ancestors
            .sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        let mut out = std::mem::take(&mut self.markers);
        out.extend(std::mem::take(&mut self.created_ancestors));
        if let Some(manifest) = self.manifest.take() {
            out.push(manifest);
        }
        out
    }
}

impl Drop for MarkerRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for m in &self.markers {
            release_marker(m);
        }
        self.created_ancestors
            .sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for anc in &self.created_ancestors {
            release_marker(anc);
        }
        if let Some(ref manifest) = self.manifest {
            release_marker(manifest);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MarkerEntry {
    refs: usize,
    is_dir: bool,
}

enum ProtectedTargetState {
    Existing { is_dir: bool },
    AbsentPlaceholder { is_dir: bool },
}

static ACTIVE_MARKERS: OnceLock<Mutex<BTreeMap<PathBuf, MarkerEntry>>> = OnceLock::new();

fn marker_registry() -> &'static Mutex<BTreeMap<PathBuf, MarkerEntry>> {
    ACTIVE_MARKERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn register_absent_mountpoint(canon: &Path, is_dir: bool) {
    if let Ok(mut reg) = marker_registry().lock() {
        let entry = reg
            .entry(canon.to_path_buf())
            .or_insert(MarkerEntry { refs: 0, is_dir });
        entry.refs = entry.refs.saturating_add(1);
        entry.is_dir |= is_dir;
    }
}

/// Atomically classifies `canon` as an existing host path or an absent/tracked placeholder
/// mountpoint under `ACTIVE_MARKERS`, eliminating concurrent wrap-vs-materialize TOCTOU
/// windows and preserving `is_dir` across concurrent sessions before `bwrap` materializes disk state.
fn classify_and_acquire_protected_target(
    canon: &Path,
    wants_dir: bool,
) -> Result<ProtectedTargetState, SandboxError> {
    let mut reg = marker_registry()
        .lock()
        .map_err(|_| SandboxError::Process("bwrap marker registry lock poisoned".to_string()))?;
    if let Some(entry) = reg.get_mut(canon) {
        let resolved_is_dir = match std::fs::symlink_metadata(canon) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SandboxError::ProtectedSymlinkEscape {
                        path: canon.to_path_buf(),
                        detail: "tracked absent protected mountpoint became a symlink".to_string(),
                    });
                }
                let disk_is_dir = meta.file_type().is_dir();
                entry.is_dir = disk_is_dir;
                disk_is_dir
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => entry.is_dir,
            Err(e) => return Err(SandboxError::Io(e)),
        };
        entry.refs = entry.refs.saturating_add(1);
        return Ok(ProtectedTargetState::AbsentPlaceholder {
            is_dir: resolved_is_dir,
        });
    }
    match std::fs::symlink_metadata(canon) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SandboxError::ProtectedSymlinkEscape {
                    path: canon.to_path_buf(),
                    detail: "Linux bubblewrap cannot bind-mount a symlink entry read-only inside a writable root"
                        .to_string(),
                });
            }
            Ok(ProtectedTargetState::Existing {
                is_dir: meta.file_type().is_dir(),
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            reg.insert(
                canon.to_path_buf(),
                MarkerEntry {
                    refs: 1,
                    is_dir: wants_dir,
                },
            );
            Ok(ProtectedTargetState::AbsentPlaceholder { is_dir: wants_dir })
        }
        Err(e) => Err(SandboxError::Io(e)),
    }
}

fn prepare_daemon_marker_dir(
    marker_dir: &Path,
    existing_writable_dirs: &[PathBuf],
) -> Result<PathBuf, SandboxError> {
    let pre_canon = canonicalize_best_effort(marker_dir);
    if existing_writable_dirs
        .iter()
        .any(|w| pre_canon.starts_with(w))
    {
        return Err(SandboxError::Process(format!(
            "bwrap marker directory `{}` must never lie inside a child-writable root",
            pre_canon.display()
        )));
    }
    match std::fs::symlink_metadata(marker_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(SandboxError::ProtectedSymlinkEscape {
                    path: marker_dir.to_path_buf(),
                    detail: "bwrap marker directory cannot be a symlink or non-directory"
                        .to_string(),
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(marker_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // best-effort: keep daemon-private marker directory owner-only (0700).
                let _ =
                    std::fs::set_permissions(marker_dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        Err(e) => return Err(SandboxError::Io(e)),
    }
    let meta = std::fs::symlink_metadata(marker_dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(SandboxError::ProtectedSymlinkEscape {
            path: marker_dir.to_path_buf(),
            detail: "bwrap marker directory cannot be a symlink or non-directory".to_string(),
        });
    }
    let canon = std::fs::canonicalize(marker_dir)?;
    if existing_writable_dirs.iter().any(|w| canon.starts_with(w)) {
        return Err(SandboxError::Process(format!(
            "bwrap marker directory `{}` must never lie inside a child-writable root",
            canon.display()
        )));
    }
    Ok(canon)
}

fn ensure_pinned_ancestor_dir(
    anc: &Path,
    guard: &mut MarkerRollbackGuard,
) -> Result<(), SandboxError> {
    if guard
        .created_ancestors
        .iter()
        .any(|existing| existing == anc)
    {
        return Ok(());
    }
    let mut reg = marker_registry()
        .lock()
        .map_err(|_| SandboxError::Process("bwrap marker registry lock poisoned".to_string()))?;
    if let Some(entry) = reg.get_mut(anc) {
        let meta = std::fs::symlink_metadata(anc)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(SandboxError::ProtectedSymlinkEscape {
                path: anc.to_path_buf(),
                detail:
                    "intermediate ancestor of absent protected path is a symlink or non-directory"
                        .to_string(),
            });
        }
        entry.refs = entry.refs.saturating_add(1);
        guard.created_ancestors.push(anc.to_path_buf());
        return Ok(());
    }
    match std::fs::symlink_metadata(anc) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(SandboxError::ProtectedSymlinkEscape {
                    path: anc.to_path_buf(),
                    detail: "intermediate ancestor of absent protected path is a symlink or non-directory"
                        .to_string(),
                });
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(anc)?;
            reg.insert(
                anc.to_path_buf(),
                MarkerEntry {
                    refs: 1,
                    is_dir: true,
                },
            );
            guard.created_ancestors.push(anc.to_path_buf());
            Ok(())
        }
        Err(e) => Err(SandboxError::Io(e)),
    }
}

/// Maximum attempts to create an exclusive ephemeral read-only placeholder in the marker directory.
const MAX_PLACEHOLDER_CREATE_ATTEMPTS: u64 = 16;

fn next_placeholder_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn resolve_placeholder_parent(
    marker_dir: Option<&Path>,
    existing_writable_dirs: &[PathBuf],
) -> Result<PathBuf, SandboxError> {
    let parent = match marker_dir {
        Some(md)
            if std::fs::symlink_metadata(md)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir()) =>
        {
            canonicalize_best_effort(md)
        }
        _ => canonicalize_best_effort(&std::env::temp_dir()),
    };
    if existing_writable_dirs.iter().any(|w| parent.starts_with(w)) {
        return Err(SandboxError::Process(format!(
            "bwrap placeholder parent `{}` must never lie inside a child-writable root",
            parent.display()
        )));
    }
    Ok(parent)
}

/// What the tools in a box find in the place of a protected file that does not exist: nothing, or
/// what a file of its kind needs to be valid, because a check of every file of the project reads it.
fn content_of_a_placeholder(absent: &Path) -> &'static str {
    match absent.extension().and_then(std::ffi::OsStr::to_str) {
        Some("json") => "{}\n",
        _ => "",
    }
}

/// The line that makes git leave out the file at `path` of the tree, and no other: a pattern that
/// starts at the root, with no letter that means more than itself.
fn line_for_git(path: &Path) -> String {
    let mut line = String::from("/");
    for letter in path.to_string_lossy().chars() {
        if matches!(letter, '*' | '?' | '[' | '\\' | ' ') {
            line.push('\\');
        }
        line.push(letter);
    }
    line.push('\n');
    line
}

/// Creates a fresh exclusive `0444` regular file (`create_new(true)`) with `content`, to serve as
/// the read-only bind source for absent protected files.
fn create_ephemeral_ro_placeholder(
    marker_dir: Option<&Path>,
    existing_writable_dirs: &[PathBuf],
    content: &str,
) -> Result<PathBuf, SandboxError> {
    let parent_dir = resolve_placeholder_parent(marker_dir, existing_writable_dirs)?;
    let pid = std::process::id();
    for _ in 0..MAX_PLACEHOLDER_CREATE_ATTEMPTS {
        let seq = next_placeholder_seq();
        let candidate = parent_dir.join(format!(".yunta-bwrap-ro-{pid}-{seq}"));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                std::io::Write::write_all(&mut file, content.as_bytes())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // best-effort: mark ephemeral file placeholder read-only (0444).
                    let _ = std::fs::set_permissions(
                        &candidate,
                        std::fs::Permissions::from_mode(0o444),
                    );
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(SandboxError::Io(e)),
        }
    }
    Err(SandboxError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot allocate exclusive bwrap file placeholder",
    )))
}

/// Creates a fresh exclusive `0555` empty directory (`create_dir`) to serve as the read-only
/// bind source for absent protected directories (such as `~/.codex/skills`).
fn create_ephemeral_ro_dir_placeholder(
    marker_dir: Option<&Path>,
    existing_writable_dirs: &[PathBuf],
) -> Result<PathBuf, SandboxError> {
    let parent_dir = resolve_placeholder_parent(marker_dir, existing_writable_dirs)?;
    let pid = std::process::id();
    for _ in 0..MAX_PLACEHOLDER_CREATE_ATTEMPTS {
        let seq = next_placeholder_seq();
        let candidate = parent_dir.join(format!(".yunta-bwrap-rodir-{pid}-{seq}"));
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // best-effort: mark ephemeral directory placeholder read-only (0555).
                    let _ = std::fs::set_permissions(
                        &candidate,
                        std::fs::Permissions::from_mode(0o555),
                    );
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(SandboxError::Io(e)),
        }
    }
    Err(SandboxError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot allocate exclusive bwrap directory placeholder",
    )))
}

fn write_marker_manifest(marker_dir: &Path, markers: &[PathBuf]) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let payload = serde_json::to_vec(markers)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let pid = std::process::id();
    for _ in 0..MAX_PLACEHOLDER_CREATE_ATTEMPTS {
        let seq = next_placeholder_seq();
        let candidate = marker_dir.join(format!("{MARKER_MANIFEST_PREFIX}{pid}-{seq}.json"));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(&payload)?;
                file.flush()?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // best-effort: mark marker manifest read-only (0444).
                    let _ = std::fs::set_permissions(
                        &candidate,
                        std::fs::Permissions::from_mode(0o444),
                    );
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot allocate exclusive bwrap marker manifest",
    ))
}

fn is_marker_manifest_path(path: &Path) -> bool {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| name.starts_with(MARKER_MANIFEST_PREFIX) && name.ends_with(".json"))
}

fn is_ephemeral_placeholder_path(path: &Path) -> bool {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| {
            name.starts_with(".yunta-bwrap-ro-") || name.starts_with(".yunta-bwrap-rodir-")
        })
}

fn remove_empty_marker_if_safe(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    let is_ours = is_marker_manifest_path(path) || is_ephemeral_placeholder_path(path);
    if meta.file_type().is_file() && (meta.len() == 0 || is_ours) {
        return std::fs::remove_file(path).is_ok();
    }
    if meta.file_type().is_dir() {
        match std::fs::remove_dir(path) {
            Ok(()) => return true,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                // Only widen `0555` directory placeholder permissions if verified empty first,
                // so a non-empty host directory can never be chmod'd.
                let is_empty = std::fs::read_dir(path)
                    .ok()
                    .is_some_and(|mut it| it.next().is_none());
                if is_empty {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        // best-effort: restore owner write bit on empty 0555 placeholder dir before removal.
                        let _ =
                            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
                    }
                    return std::fs::remove_dir(path).is_ok();
                }
            }
            Err(_) => {}
        }
    }
    false
}

/// Releases one box reference to an absent protected-path mountpoint (or tracked temporary
/// ancestor directory / ephemeral placeholder / crash-recovery manifest), removing empty 0-byte
/// files and still-empty directories atomically under the marker registry only after the last
/// referencing box exits.
pub fn release_marker(path: &Path) {
    let Ok(mut reg) = marker_registry().lock() else {
        return;
    };
    let should_remove = match reg.get_mut(path) {
        Some(entry) if entry.refs > 1 => {
            entry.refs -= 1;
            false
        }
        Some(_) => {
            reg.remove(path);
            true
        }
        None => false,
    };
    if should_remove {
        // best-effort: remove empty marker file/dir once the final box reference drops.
        let _ = remove_empty_marker_if_safe(path);
    }
}

/// Sweeps stale `bwrap` absent-path marker manifests and orphaned pre-manifest placeholders
/// stored exclusively in daemon-private `<data_dir>/bwrap-markers/` left by an earlier crashed
/// daemon (`SIGKILL`), reading each manifest with `O_NOFOLLOW | O_NONBLOCK` and a strict `1 MiB`
/// size cap and removing only recorded 0-byte files and still-empty directories not referenced
/// by any live session.
pub fn sweep_stale_markers(data_dir: &Path) -> usize {
    use std::io::Read as _;

    let raw_markers_root = data_dir.join(BWRAP_MARKERS_DIR_NAME);
    if !std::fs::symlink_metadata(&raw_markers_root)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return 0;
    }
    // Canonicalize `markers_root` so live manifest/placeholder paths match canonical keys
    // stored in `ACTIVE_MARKERS` even when `data_dir` has a symlinked ancestor.
    let Ok(markers_root) = std::fs::canonicalize(&raw_markers_root) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(&markers_root) else {
        return 0;
    };
    let mut manifests = Vec::new();
    let mut orphan_placeholders = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_file() && is_marker_manifest_path(&path) {
            manifests.push(path);
        } else if (meta.file_type().is_file() || meta.file_type().is_dir())
            && is_ephemeral_placeholder_path(&path)
        {
            orphan_placeholders.push(path);
        }
    }
    let mut swept = 0usize;
    let Ok(reg) = marker_registry().lock() else {
        return 0;
    };
    for manifest in manifests {
        if reg.contains_key(&manifest) {
            continue;
        }
        if let Ok(file) = open_nofollow_regular_file(&manifest) {
            let mut buf = Vec::new();
            let read_ok = file
                .take(MAX_MARKER_MANIFEST_BYTES.saturating_add(1))
                .read_to_end(&mut buf)
                .is_ok()
                && (buf.len() as u64) <= MAX_MARKER_MANIFEST_BYTES;
            if read_ok {
                if let Ok(paths) = serde_json::from_slice::<Vec<PathBuf>>(&buf) {
                    for p in paths {
                        if !reg.contains_key(&p)
                            && !path_traverses_symlink(&p)
                            && remove_empty_marker_if_safe(&p)
                        {
                            swept = swept.saturating_add(1);
                        }
                    }
                }
            }
        }
        // best-effort: remove processed crash-recovery manifest file.
        let _ = remove_empty_marker_if_safe(&manifest);
    }
    for ph in orphan_placeholders {
        if !reg.contains_key(&ph) && remove_empty_marker_if_safe(&ph) {
            swept = swept.saturating_add(1);
        }
    }
    swept
}

fn path_traverses_symlink(path: &Path) -> bool {
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp.as_os_str());
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return true;
            }
        }
    }
    false
}

/// Returns repository-relative forward-slash paths of active absent protected-path mountpoints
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confinement::{ResourceLimits, SystemPart};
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
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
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

    /// The sandbox knows no CLI's directory names: a caller marks a directory with a trailing
    /// separator, as the provider catalog's directory entries reach it, and only the tree's own
    /// `.git` and `.yunta` are directories by name.
    #[test]
    fn an_absent_protected_path_is_a_directory_only_when_its_caller_marks_it() {
        assert!(is_absent_protected_dir(Path::new("/home/a/.codex/hooks/")));
        assert!(!is_absent_protected_dir(Path::new("/home/a/.codex/hooks")));
        assert!(!is_absent_protected_dir(Path::new("/home/a/.codex/skills")));
        assert!(!is_absent_protected_dir(Path::new(
            "/home/a/.codex/hooks.json"
        )));
        assert!(is_absent_protected_dir(Path::new("/tree/.git")));
        assert!(is_absent_protected_dir(Path::new("/tree/.yunta")));
    }

    #[test]
    fn absent_protected_paths_use_ephemeral_ro_placeholder_without_creating_host_zero_mode_markers()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let home_codex = tmp.path().join("home/.codex");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&home_codex).expect("codex");
        let absent_tree = tree.join("AGENTS.md");
        let absent_nested = tree.join(".github/workflows/ci.yml");
        let absent_yunta = tree.join(".yunta");
        let absent_yunta_cfg = tree.join(".yunta/config.yaml");
        let absent_acceptance_dir = tree.join("acceptance/");
        let absent_home_hooks = home_codex.join("hooks.json");
        let absent_home_skills = home_codex.join("skills/");
        assert!(!absent_tree.exists());
        assert!(!absent_home_hooks.exists());
        assert!(!absent_home_skills.exists());

        let marker_dir = tmp.path().join("data").join(BWRAP_MARKERS_DIR_NAME);
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), home_codex.clone()],
            protected: vec![
                absent_tree.clone(),
                absent_nested.clone(),
                absent_yunta.clone(),
                absent_yunta_cfg.clone(),
                absent_acceptance_dir.clone(),
                absent_home_hooks.clone(),
                absent_home_skills.clone(),
            ],
            unreadable: Vec::new(),
            readable: vec![tree.clone(), home_codex.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(marker_dir.clone()),
        };

        let bwrap_bin = PathBuf::from("/usr/bin/bwrap");
        let sess_dir = tmp.path().join("sess");
        std::fs::create_dir_all(&sess_dir).expect("sess");
        // Plant a hostile symlink at the old fixed placeholder path to prove unique allocation never follows it.
        #[cfg(unix)]
        {
            let secret = tmp.path().join("host-secret.txt");
            std::fs::write(&secret, "TOP_SECRET").unwrap();
            std::os::unix::fs::symlink(&secret, sess_dir.join(".yunta-ro-placeholder")).unwrap();
        }
        let mut conf = conf;
        conf.session_dir = Some(sess_dir.clone());
        let w1 = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            bwrap_bin.clone(),
        )
        .expect("wrap 1");
        // Neither worktree nor host `$HOME` may be mutated with `000` marker files before launch.
        assert!(
            !absent_tree.exists(),
            "must not create host 000 marker in tree"
        );
        assert!(
            !absent_home_hooks.exists(),
            "must never create host 000 marker in user $HOME/.codex/hooks.json before launch"
        );
        // Trailing-slash protected directory (`acceptance/`) gets a directory placeholder too,
        // and nested `.yunta/config.yaml` under absent `.yunta` does not crash with ENOENT.
        let canon_acceptance = path_str(&canonicalize_best_effort(&absent_acceptance_dir));
        let acceptance_placeholder = w1
            .args
            .windows(3)
            .find_map(|w| {
                (w[0] == "--ro-bind" && w[2] == canon_acceptance && w[1] != canon_acceptance)
                    .then(|| PathBuf::from(&w[1]))
            })
            .expect("acceptance dir placeholder mount");
        assert!(
            acceptance_placeholder.is_dir(),
            "trailing-slash absent protected dir must bind a directory placeholder"
        );
        assert!(
            acceptance_placeholder.starts_with(canonicalize_best_effort(&marker_dir)),
            "ephemeral placeholders must live strictly in daemon-private marker_dir"
        );
        // Nested absent protected paths pin their created intermediate ancestors against rename bypass.
        let canon_gh = path_str(&canonicalize_best_effort(&tree.join(".github")));
        let canon_wf = path_str(&canonicalize_best_effort(&tree.join(".github/workflows")));
        assert!(w1
            .args
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == canon_gh && w[2] == canon_gh));
        assert!(w1
            .args
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == canon_wf && w[2] == canon_wf));

        let canon_absent_tree = path_str(&canonicalize_best_effort(&absent_tree));
        let canon_absent_nested = path_str(&canonicalize_best_effort(&absent_nested));
        let canon_home_hooks = path_str(&canonicalize_best_effort(&absent_home_hooks));
        let canon_home_skills = path_str(&canonicalize_best_effort(&absent_home_skills));
        assert!(w1.args.windows(3).any(|w| {
            w[0] == "--ro-bind"
                && w[2] == canon_absent_tree
                && w[1] != canon_absent_tree
                && !w[1].contains("host-secret.txt")
        }));
        assert!(w1.args.windows(3).any(|w| {
            w[0] == "--ro-bind"
                && w[2] == canon_absent_nested
                && w[1] != canon_absent_nested
                && !w[1].contains("host-secret.txt")
        }));
        // Absent protected files inside writable `$HOME` provider state dirs MUST also be bound
        // read-only to the ephemeral file placeholder so agents cannot plant `~/.codex/hooks.json`.
        let hooks_placeholder = w1
            .args
            .windows(3)
            .find_map(|w| {
                (w[0] == "--ro-bind" && w[2] == canon_home_hooks && w[1] != canon_home_hooks)
                    .then(|| PathBuf::from(&w[1]))
            })
            .expect("hooks placeholder mount");
        assert!(
            hooks_placeholder.is_file(),
            "absent protected file must bind a regular file placeholder: {}",
            hooks_placeholder.display()
        );
        assert!(!hooks_placeholder
            .to_string_lossy()
            .contains("host-secret.txt"));
        // Absent protected directories (e.g. `~/.codex/skills`) MUST bind an empty read-only
        // directory placeholder so providers do not hit `ENOTDIR`.
        let skills_placeholder = w1
            .args
            .windows(3)
            .find_map(|w| {
                (w[0] == "--ro-bind" && w[2] == canon_home_skills && w[1] != canon_home_skills)
                    .then(|| PathBuf::from(&w[1]))
            })
            .expect("skills dir placeholder mount");
        assert!(
            skills_placeholder.is_dir(),
            "absent protected directory must bind a directory placeholder: {}",
            skills_placeholder.display()
        );
        assert!(active_markers_under(&tree).contains("AGENTS.md"));
        assert!(active_markers_under(&tree).contains(".github/workflows/ci.yml"));

        // Simulate bwrap ALREADY materializing empty mountpoints on disk BEFORE w2 wraps
        // (concurrent Session 2 joining while Session 1 is live). w2 must still recognize them
        // as tracked absent mountpoints, bind placeholders, and hold refcounts on both leaves
        // and created ancestor directories.
        std::fs::write(&absent_tree, "").unwrap();
        std::fs::write(&absent_nested, "").unwrap();
        std::fs::write(&absent_home_hooks, "").unwrap();
        std::fs::create_dir(&absent_home_skills).unwrap();

        let w2 = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            bwrap_bin,
        )
        .expect("wrap 2");
        assert!(
            w2.args.windows(3).any(|w| {
                w[0] == "--ro-bind" && w[2] == canon_home_hooks && w[1] != canon_home_hooks
            }),
            "concurrent session 2 must bind placeholder even after session 1 materialized mountpoint"
        );

        for m in &w1.cleanup_markers {
            release_marker(m);
        }
        assert!(absent_tree.exists());
        assert!(absent_nested.exists());
        assert!(tree.join(".github/workflows").is_dir());
        assert!(absent_home_hooks.exists());
        assert!(absent_home_skills.is_dir());
        assert!(active_markers_under(&tree).contains("AGENTS.md"));

        // Final release removes 0-byte mountpoints, empty dir mountpoints, ephemeral placeholders,
        // crash-recovery manifests, and empty created ancestor dirs.
        for m in &w2.cleanup_markers {
            release_marker(m);
        }
        assert!(!absent_tree.exists());
        assert!(!absent_nested.exists());
        assert!(!absent_home_hooks.exists());
        assert!(!absent_home_skills.exists());
        assert!(!tree.join(".github").exists());
        assert!(active_markers_under(&tree).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_protected_path_is_refused_and_cannot_punch_read_hole_in_bwrap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let ssh = home.join(".ssh");
        let tree = tmp.path().join("tree");
        std::fs::create_dir_all(&ssh).expect("ssh");
        std::fs::create_dir_all(&tree).expect("tree");
        let secret = ssh.join("id_ed25519");
        std::fs::write(&secret, "SSH_PRIVATE_KEY").expect("secret");
        let agents_link = tree.join("AGENTS.md");
        std::os::unix::fs::symlink(&secret, &agents_link).expect("symlink");

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: vec![agents_link],
            unreadable: vec![home.clone(), ssh.clone()],
            readable: vec![tree.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
        };
        let err = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect_err("escaping symlink in protected path must fail closed");
        assert!(matches!(err, SandboxError::ProtectedSymlinkEscape { .. }));

        // Even an IN-TREE symlink (`CLAUDE.md -> notes.md`) must be refused on Linux bwrap
        // because `mount(MS_BIND)` follows symlinks and would leave `CLAUDE.md` unlinkable.
        let notes = tree.join("notes.md");
        std::fs::write(&notes, "ok").expect("notes");
        let in_tree_link = tree.join("CLAUDE.md");
        std::os::unix::fs::symlink(&notes, &in_tree_link).expect("in-tree symlink");
        let in_tree_conf = Confinement {
            protected: vec![in_tree_link],
            ..conf
        };
        let in_tree_err = wrap_with_bin(
            &in_tree_conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect_err("in-tree symlink in protected path must fail closed on bwrap");
        assert!(matches!(
            in_tree_err,
            SandboxError::ProtectedSymlinkEscape { .. }
        ));
    }

    #[test]
    fn wrap_error_rolls_back_created_markers_and_expands_unreadable_leaf_globs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let sess = tmp.path().join("r/run1/s/1");
        let markers_dir = tmp.path().join(BWRAP_MARKERS_DIR_NAME);
        let cfg_dir = tmp.path().join("home/.config");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&sess).expect("sess");
        std::fs::create_dir_all(&markers_dir).expect("markers_dir");
        std::fs::create_dir_all(&cfg_dir).expect("cfg");
        let key_file = cfg_dir.join("prod.key");
        let ok_file = cfg_dir.join("readme.txt");
        std::fs::write(&key_file, "SECRET_KEY").expect("key");
        std::fs::write(&ok_file, "ok").expect("ok");

        // 1. Failing later in `wrap_with_bin` (env_endpoints without helper_binary) must roll back
        //    created ancestor dirs and active markers cleanly.
        let sock = tmp.path().join("db.sock");
        std::fs::write(&sock, "").expect("sock");
        let bad_conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: vec![tree.join(".github/workflows/ci.yml")],
            unreadable: Vec::new(),
            readable: vec![tree.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: vec![crate::confinement::EnvEndpoint {
                service: "pg".to_string(),
                socket_path: sock,
                loopback_port: None,
            }],
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(sess.clone()),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(markers_dir.clone()),
        };
        assert!(wrap_with_bin(
            &bad_conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .is_err());
        assert!(
            !tree.join(".github").exists(),
            "error rollback must prune newly created ancestor directories"
        );
        assert!(
            active_markers_under(&tree).is_empty(),
            "error rollback must release all registered markers"
        );

        // 2. Leaf-glob `unreadable` entries (`~/.config/*.key`) must expand to `/dev/null` masks
        //    on matching files while leaving non-matching siblings untouched.
        let glob_conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: Vec::new(),
            unreadable: vec![cfg_dir.join("*.key")],
            readable: vec![tree.clone(), cfg_dir.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(sess.clone()),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(markers_dir.clone()),
        };
        let wrapped = wrap_with_bin(
            &glob_conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("wrap glob");
        let canon_key = path_str(&canonicalize_best_effort(&key_file));
        let canon_ok = path_str(&canonicalize_best_effort(&ok_file));
        assert!(wrapped
            .args
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == canon_key));
        assert!(!wrapped
            .args
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == canon_ok));

        // 3. Forged manifests planted by a confined child in writable `session_dir` must be
        //    ignored completely; daemon-private `bwrap-markers` sweeps only recorded 0-byte files
        //    & empty dirs, never deletes non-empty files, never chmods non-empty 0555 dirs, and
        //    reports the exact removed count.
        let canon_tmp = canonicalize_best_effort(tmp.path());
        let forged_victim = canon_tmp.join("host-sentinel.empty");
        std::fs::write(&forged_victim, "").unwrap();
        let _forged_manifest =
            write_marker_manifest(&sess, std::slice::from_ref(&forged_victim)).expect("forged");

        let stale_empty = canon_tmp.join("stale-hooks.json");
        let stale_nonempty = canon_tmp.join("user-hooks.json");
        let stale_dir = canon_tmp.join("stale-skills");
        let nonempty_ro_dir = canon_tmp.join("nonempty-ro-dir");
        std::fs::write(&stale_empty, "").unwrap();
        std::fs::write(&stale_nonempty, "{\"keep\":true}").unwrap();
        std::fs::create_dir(&stale_dir).unwrap();
        std::fs::create_dir(&nonempty_ro_dir).unwrap();
        std::fs::write(nonempty_ro_dir.join("keep.txt"), "keep").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&nonempty_ro_dir, std::fs::Permissions::from_mode(0o555))
                .unwrap();
        }
        let manifest = write_marker_manifest(
            &markers_dir,
            &[
                stale_empty.clone(),
                stale_nonempty.clone(),
                stale_dir.clone(),
                nonempty_ro_dir.clone(),
            ],
        )
        .expect("manifest");
        let swept = sweep_stale_markers(tmp.path());
        assert_eq!(
            swept, 2,
            "exact swept count must include only the 2 actually removed entries"
        );
        assert!(
            forged_victim.exists(),
            "forged manifest inside child-writable session_dir must be ignored"
        );
        assert!(!stale_empty.exists());
        assert!(!stale_dir.exists());
        assert!(!manifest.exists());
        assert!(
            stale_nonempty.exists(),
            "stale sweep must never delete a non-empty user file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&nonempty_ro_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o555,
                "stale sweep must never widen permissions on a non-empty 0555 directory"
            );
            std::fs::set_permissions(&nonempty_ro_dir, std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }

        // 4. Orphaned pre-manifest placeholders inside `bwrap-markers` are swept, while absent
        //    parent+child (`docs`, `docs/spec.md`) without trailing `/` bind a dir placeholder,
        //    and absent paths under an existing protected dir (`existing_dir/child.yml`) are skipped.
        let orphan_file = markers_dir.join(".yunta-bwrap-ro-999-1");
        let orphan_dir = markers_dir.join(".yunta-bwrap-rodir-999-2");
        std::fs::write(&orphan_file, "").unwrap();
        std::fs::create_dir(&orphan_dir).unwrap();
        assert_eq!(sweep_stale_markers(tmp.path()), 2);
        assert!(!orphan_file.exists());
        assert!(!orphan_dir.exists());

        let existing_prot_dir = tree.join("existing_prot");
        std::fs::create_dir_all(&existing_prot_dir).unwrap();
        let nested_conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: vec![
                tree.join("docs"),
                tree.join("docs/spec.md"),
                existing_prot_dir.clone(),
                existing_prot_dir.join("absent_child.yml"),
            ],
            unreadable: Vec::new(),
            readable: vec![tree.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(sess),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(markers_dir),
        };
        let nested_wrapped = wrap_with_bin(
            &nested_conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("absent parent+child and absent child under existing dir must wrap cleanly");
        let canon_docs = path_str(&canonicalize_best_effort(&tree.join("docs")));
        let docs_ph = nested_wrapped
            .args
            .windows(3)
            .find_map(|w| {
                (w[0] == "--ro-bind" && w[2] == canon_docs && w[1] != canon_docs)
                    .then(|| PathBuf::from(&w[1]))
            })
            .expect("docs absent parent must get a placeholder");
        assert!(
            docs_ph.is_dir(),
            "absent parent with protected descendant must get a directory placeholder"
        );
        let canon_absent_under_existing = path_str(&canonicalize_best_effort(
            &existing_prot_dir.join("absent_child.yml"),
        ));
        assert!(
            !nested_wrapped
                .args
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[2] == canon_absent_under_existing),
            "absent descendant under an existing protected directory must be skipped to avoid EROFS"
        );
        for m in &nested_wrapped.cleanup_markers {
            release_marker(m);
        }
    }

    /// The folders of the person have a layer that takes what the tools write. Where `bwrap` has
    /// none, a folder whose tool needs to write in it is an empty one, and the others only read.
    #[cfg(unix)]
    #[test]
    fn a_folder_of_the_person_has_a_layer_or_an_empty_folder_where_its_tool_writes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("root");
        let (tree, person) = (root.join("tree"), root.join("person"));
        std::fs::create_dir(&tree).expect("tree");
        let places = [".cargo", ".cargo/bin", ".npm", "go", "tool.conf"];
        for folder in [".cargo/bin", ".npm", "go/bin", "go/pkg"] {
            std::fs::create_dir_all(person.join(folder)).expect("folder");
        }
        std::fs::write(person.join("tool.conf"), "").expect("file");
        let readable = places.map(|place| person.join(place)).to_vec();
        let mut home = crate::tools_home::ToolsHome::new(&root, &person, &readable);
        home.path.clone_from(&person);
        home.downloads = true;
        let conf = Confinement {
            unreadable: vec![person.clone()],
            readable,
            tools_home: Some(home),
            ..crate::confinement::tests::writable_box(&tree, vec![tree.clone()])
        };
        let mounts = |answer: &str| {
            let bwrap = root.join(format!("bwrap-{answer}"));
            std::fs::write(&bwrap, format!("#!/bin/sh\nexit {answer}\n")).expect("bwrap");
            std::fs::set_permissions(&bwrap, PermissionsExt::from_mode(0o755)).expect("mode");
            let (shell, mode) = (Path::new("/bin/sh"), DevProcMode::FreshDevProc);
            let args = wrap_with_bin(&conf, shell, &[], mode, bwrap)
                .expect("wrap")
                .args;
            let is_of_the_person = |place: &&String| Path::new(place).starts_with(&person);
            let mounts = args.windows(2).filter(|pair| is_of_the_person(&&pair[1]));
            mounts
                .filter(|pair| pair[0].starts_with("--"))
                .map(|pair| {
                    let place = Path::new(&pair[1]).strip_prefix(&person).expect("place");
                    format!("{} {}", pair[0], place.display())
                })
                .collect::<Vec<_>>()
        };
        let layer = |place: &str| {
            [
                format!("--overlay-src {place}"),
                format!("--tmp-overlay {place}"),
            ]
        };
        let mut layered = vec!["--tmpfs ".to_string()];
        layered.extend([".cargo", ".npm", "go"].into_iter().flat_map(layer));
        layered.push("--ro-bind tool.conf".to_string());
        assert_eq!(mounts("0"), layered);
        let bare = [
            "--tmpfs ",
            "--ro-bind .cargo",
            "--ro-bind go",
            "--ro-bind tool.conf",
            "--tmpfs .npm",
            "--ro-bind .cargo/bin",
            "--tmpfs go/pkg",
        ];
        assert_eq!(mounts("1"), bare);
    }

    #[test]
    fn deeper_readable_inside_writable_root_does_not_turn_subdir_read_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let sub = tree.join("bin");
        std::fs::create_dir_all(&sub).expect("sub");
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: vec![tree.clone(), sub.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
        };
        let wrapped = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("wrap");
        let canon_sub = path_str(&canonicalize_best_effort(&sub));
        assert!(
            !wrapped
                .args
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[2] == canon_sub),
            "deeper readable subdir inside writable tree must not be overlaid read-only: {:?}",
            wrapped.args
        );
    }

    /// `bwrap` takes from a device what makes it one, unless the mount says otherwise.
    #[test]
    fn a_device_that_a_person_names_works_in_the_box() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = canonicalize_best_effort(tmp.path());
        let mut conf = crate::confinement::tests::writable_box(&tree, vec![tree.clone()]);
        let socket = tree.join("theirs.sock");
        let _listening = std::os::unix::net::UnixListener::bind(&socket).expect("socket");
        let named = [Path::new("/dev/null"), &socket, &tree.join("not there")];
        conf.system = named.map(|path| SystemPart::Path(path.into())).to_vec();

        let bwrap = PathBuf::from("/usr/bin/bwrap");
        let mode = DevProcMode::FreshDevProc;
        let wrapped = wrap_with_bin(&conf, Path::new("/bin/true"), &[], mode, bwrap).expect("wrap");
        let mounts = |path: &Path| -> Vec<&str> {
            let three = wrapped.args.windows(3);
            let of_it = three.filter(|three| three.iter().skip(1).all(|at| *at == path_str(path)));
            of_it
                .filter_map(|three| three.first().map(String::as_str))
                .collect()
        };
        assert_eq!(mounts(Path::new("/dev/null")), ["--dev-bind"]);
        assert_eq!(mounts(&socket), ["--bind"]);
        assert_eq!(mounts(&tree.join("not there")), [""; 0]);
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
            system: Vec::new(),
            env_endpoints: vec![EnvEndpoint {
                service: "postgres".to_string(),
                socket_path: sock,
                loopback_port: Some(5432),
            }],
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
        };

        let err = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect_err("env_endpoints without helper_binary must fail closed");
        assert_eq!(command_exit_code(&conf, Some(125)), None);
        assert_eq!(command_exit_code(&conf, Some(143)), None);
        assert_eq!(command_exit_code(&conf, Some(1)), Some(1));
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

    /// A box whose only network is the egress proxy on a Unix socket reaches that proxy only
    /// through `yunta sandbox-helper`: with no helper binary it is refused with the reason,
    /// never run with no proxy, and with one the helper carries the socket.
    #[test]
    fn wrap_with_bin_refuses_a_proxy_socket_without_helper_binary() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let tree = tmp.path().join("tree");
        let sock = tmp.path().join("proxy.sock");
        let helper = tmp.path().join("yunta");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        std::fs::write(&sock, "").expect("touch sock");
        std::fs::write(&helper, "").expect("touch helper");

        let proxied = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: vec![tree.clone()],
            network: Network::Proxy(ProxyEndpoint::UnixSocket {
                socket_path: sock.clone(),
                token: "proxy-token".to_string(),
            }),
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
        };
        let wrap = |conf: &Confinement| {
            wrap_with_bin(
                conf,
                Path::new("/bin/sh"),
                &[],
                DevProcMode::FreshDevProc,
                PathBuf::from("/usr/bin/bwrap"),
            )
        };

        let err =
            wrap(&proxied).expect_err("a proxy socket without helper_binary must fail closed");
        let SandboxError::Unavailable {
            backend: "bwrap",
            reason,
            ..
        } = &err
        else {
            panic!("expected Unavailable(bwrap), got {err:?}");
        };
        assert!(
            reason.contains("the egress proxy's Unix socket"),
            "the refusal names what needed the helper: {reason}"
        );

        let wrapped = wrap(&Confinement {
            helper_binary: Some(helper.clone()),
            ..proxied
        })
        .expect("a proxy socket with a helper binary wraps");
        let canon_helper = path_str(&std::fs::canonicalize(&helper).unwrap());
        let canon_sock = path_str(&std::fs::canonicalize(&sock).unwrap());
        assert!(wrapped
            .args
            .windows(2)
            .any(|w| w[0] == path_str(&helper) && w[1] == "sandbox-helper"));
        assert!(wrapped.args.windows(4).any(|w| w[0] == "--proxy-socket"
            && w[1] == canon_sock
            && w[2] == "--proxy-token"
            && w[3] == "proxy-token"));
        assert!(
            wrapped
                .args
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == canon_helper && w[2] == canon_helper),
            "the helper binary is mounted read-only"
        );
    }

    #[test]
    fn wrap_with_bin_refuses_replaceable_files_and_wildcards_instead_of_dropping_them() {
        use crate::confinement::ReplaceableFile;

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let tree = tmp.path().join("tree");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        std::fs::create_dir_all(&home).expect("mkdir home");
        let base = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            replaceable: Vec::new(),
            protected: Vec::new(),
            unreadable: vec![home.clone()],
            readable: vec![tree.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
        };
        let wrap = |conf: &Confinement| {
            wrap_with_bin(
                conf,
                Path::new("/bin/sh"),
                &[],
                DevProcMode::FreshDevProc,
                PathBuf::from("/usr/bin/bwrap"),
            )
        };

        let replaceable = Confinement {
            replaceable: vec![ReplaceableFile {
                target: home.join(".claude.json"),
                temporary: home.join(".claude.json.tmp.*"),
            }],
            ..base.clone()
        };
        assert!(!SandboxBackend::Bubblewrap.replaces_files());
        assert!(
            matches!(
                wrap(&replaceable),
                Err(SandboxError::ReplaceableFileUnsupported {
                    backend: "bubblewrap",
                    ..
                })
            ),
            "bwrap must refuse a replaceable file"
        );

        let mut wildcard_writable = base.clone();
        wildcard_writable
            .writable
            .push(home.join(".claude.json.tmp.*"));
        assert!(matches!(
            wrap(&wildcard_writable),
            Err(SandboxError::WildcardPath {
                list: "writable",
                ..
            })
        ));
        let mut wildcard_readable = base;
        wildcard_readable.readable.push(home.join(".cargo/*"));
        assert!(matches!(
            wrap(&wildcard_readable),
            Err(SandboxError::WildcardPath {
                list: "readable",
                ..
            })
        ));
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
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(session.clone()),
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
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

    #[test]
    fn duplicate_protected_file_and_dir_entries_deduplicate_to_single_dir_placeholder() {
        let td = tempfile::tempdir().expect("tempdir");
        let tree = td.path().join("tree");
        let session = td.path().join("session");
        let marker_dir = td.path().join("bwrap-markers");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&session).expect("session");

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), session.clone()],
            protected: vec![tree.join("docs"), tree.join("docs/")],
            unreadable: Vec::new(),
            readable: vec![tree.clone(), session.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(session),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(marker_dir),
        };

        let wrapped = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("wrap_with_bin");

        let canon_docs = canonicalize_best_effort(&tree.join("docs"));
        let docs_binds: Vec<String> = wrapped
            .args
            .windows(3)
            .filter(|w| w[0] == "--ro-bind" && w[2] == path_str(&canon_docs))
            .map(|w| w[1].clone())
            .collect();
        assert_eq!(
            docs_binds.len(),
            1,
            "duplicate protected entries must emit exactly one --ro-bind: {docs_binds:?}"
        );
        let placeholder = Path::new(docs_binds.first().expect("single bind"));
        assert!(
            placeholder.is_dir(),
            "merged duplicate file + dir marker must allocate a directory placeholder: {}",
            placeholder.display()
        );
        for m in &wrapped.cleanup_markers {
            release_marker(m);
        }
    }

    #[test]
    fn marker_dir_inside_writable_root_refuses_without_creating_directory() {
        let td = tempfile::tempdir().expect("tempdir");
        let tree = td.path().join("tree");
        let session = td.path().join("session");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&session).expect("session");
        let bad_marker_dir = session.join("nested-markers");
        assert!(!bad_marker_dir.exists());

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), session.clone()],
            protected: vec![tree.join("missing.md")],
            unreadable: Vec::new(),
            readable: vec![tree.clone(), session.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(session),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(bad_marker_dir.clone()),
        };

        let err = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect_err("marker_dir inside writable session_dir must fail closed");
        assert!(
            matches!(err, SandboxError::Process(_)),
            "expected Process error, got {err:?}"
        );
        assert!(
            !bad_marker_dir.exists(),
            "rejected marker_dir must not be created inside writable root"
        );
    }

    #[test]
    fn protected_child_inside_deeper_writable_root_is_not_skipped_under_outer_protected_dir() {
        let td = tempfile::tempdir().expect("tempdir");
        let tree = td.path().join("tree");
        let outer_dir = tree.join("docs");
        let inner_writable = outer_dir.join("writable-sub");
        let inner_protected = inner_writable.join("secret.md");
        let session = td.path().join("session");
        let marker_dir = td.path().join("bwrap-markers");
        std::fs::create_dir_all(&inner_writable).expect("inner_writable");
        std::fs::write(&inner_protected, "keep").expect("inner_protected");
        std::fs::create_dir_all(&session).expect("session");

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), inner_writable.clone(), session.clone()],
            protected: vec![outer_dir.clone(), inner_protected.clone()],
            unreadable: Vec::new(),
            readable: vec![tree.clone(), session.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(session),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(marker_dir),
        };

        let wrapped = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("wrap_with_bin");

        let canon_inner = canonicalize_best_effort(&inner_protected);
        assert!(
            wrapped
                .args
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[2] == path_str(&canon_inner)),
            "protected path inside deeper writable root must still be bound read-only: {:?}",
            wrapped.args
        );
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_absent_protected_registry_hit_preserves_kind_syncs_disk_and_rejects_symlinks() {
        let td = tempfile::tempdir().expect("tempdir");
        let tree = td.path().join("tree");
        let session = td.path().join("session");
        let marker_dir = td.path().join("bwrap-markers");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&session).expect("session");

        let mk_conf = |protected: Vec<PathBuf>| Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), session.clone()],
            protected,
            unreadable: Vec::new(),
            readable: vec![tree.clone(), session.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(session.clone()),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(marker_dir.clone()),
        };

        // Session 1 acquires absent `tree/shared` as a file placeholder (not yet materialized).
        let w1 = wrap_with_bin(
            &mk_conf(vec![tree.join("shared")]),
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("session 1 wrap");
        let canon_shared = canonicalize_best_effort(&tree.join("shared"));
        let ph1 = w1
            .args
            .windows(3)
            .find(|w| w[0] == "--ro-bind" && w[2] == path_str(&canon_shared))
            .map(|w| PathBuf::from(&w[1]))
            .expect("session 1 ro-bind");
        assert!(ph1.is_file(), "session 1 must allocate file placeholder");

        // Session 2 concurrently requests `tree/shared/` while still NotFound on disk;
        // registry hit must preserve session 1's committed file kind to avoid ENOTDIR/EISDIR.
        let w2 = wrap_with_bin(
            &mk_conf(vec![tree.join("shared/")]),
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .expect("session 2 wrap");
        let ph2 = w2
            .args
            .windows(3)
            .find(|w| w[0] == "--ro-bind" && w[2] == path_str(&canon_shared))
            .map(|w| PathBuf::from(&w[1]))
            .expect("session 2 ro-bind");
        assert!(
            ph2.is_file(),
            "concurrent registry hit while unmaterialized must keep committed file kind"
        );

        // If a symlink is planted at the tracked mountpoint, direct acquisition fails closed.
        let decoys = td.path().join("decoy.txt");
        std::fs::write(&decoys, "decoy").expect("decoy");
        std::os::unix::fs::symlink(&decoys, &canon_shared).expect("plant symlink");
        let sym_err = classify_and_acquire_protected_target(&canon_shared, false);
        assert!(
            matches!(sym_err, Err(SandboxError::ProtectedSymlinkEscape { .. })),
            "symlink at tracked absent mountpoint must fail closed on registry hit"
        );
        std::fs::remove_file(&canon_shared).expect("remove symlink");

        // Once disk materializes as a directory, registry hit syncs disk kind (`is_dir = true`).
        std::fs::create_dir(&canon_shared).expect("materialize dir");
        let synced = classify_and_acquire_protected_target(&canon_shared, false)
            .expect("synced dir acquisition");
        assert!(
            matches!(
                synced,
                ProtectedTargetState::AbsentPlaceholder { is_dir: true }
            ),
            "registry hit must sync materialized disk directory kind"
        );
        release_marker(&canon_shared);

        for m in &w2.cleanup_markers {
            release_marker(m);
        }
        // Refcount > 0 after w2 releases (w1 still active), so directory still exists.
        assert!(canon_shared.exists());
        for m in &w1.cleanup_markers {
            release_marker(m);
        }
        assert!(
            !canon_shared.exists(),
            "final release must remove empty materialized marker directory"
        );
    }

    #[test]
    fn bwrap_pinned_loopback_and_readonly_file_overlays_mount_in_strict_order() {
        let td = tempfile::tempdir().unwrap();
        let tree = td.path().join("tree");
        let home = td.path().join("home");
        let backups = home.join(".claude/backups");
        let session = td.path().join("session");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::create_dir_all(&session).unwrap();

        let claude_json = home.join(".claude.json");
        std::fs::write(&claude_json, r#"{"primaryApiKey":"secret"}"#).unwrap();
        let stub = session.join("empty-claude.json");
        std::fs::write(&stub, "{}\n").unwrap();

        let bridge_sock = session.join("gw-18787.sock");
        std::fs::write(&bridge_sock, "").unwrap();
        let helper = td.path().join("yunta");
        std::fs::write(&helper, "").unwrap();

        let base = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), session.clone()],
            protected: vec![stub.clone()],
            unreadable: vec![backups.clone()],
            readable: vec![home.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: crate::confinement::ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: vec![crate::confinement::PinnedLoopbackEndpoint {
                port: 18787,
                socket_path: Some(bridge_sock.clone()),
            }],
            readonly_file_overlays: vec![(stub.clone(), claude_json.clone())],
            replaceable: Vec::new(),
            external: false,
            helper_binary: Some(helper.clone()),
            session_dir: Some(session.clone()),
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
        };

        let wrapped = wrap_with_bin(
            &base,
            Path::new("/bin/true"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .unwrap();
        let canon_stub = std::fs::canonicalize(&stub).unwrap();
        let canon_claude_json = std::fs::canonicalize(&claude_json).unwrap();
        let canon_backups = std::fs::canonicalize(&backups).unwrap();
        let canon_sock = std::fs::canonicalize(&bridge_sock).unwrap();

        let args = &wrapped.args;
        // Overlay mounts `--ro-bind <stub> <claude_json>` and `.claude/backups` is masked via `--tmpfs`.
        assert!(args.windows(3).any(|w| {
            w[0] == "--ro-bind"
                && w[1] == canon_stub.to_string_lossy()
                && w[2] == canon_claude_json.to_string_lossy()
        }));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == canon_backups.to_string_lossy()));
        // Pinned loopback bridge socket is bind-mounted and passed to `sandbox-helper`.
        assert!(args.windows(3).any(|w| {
            w[0] == "--bind"
                && w[1] == canon_sock.to_string_lossy()
                && w[2] == canon_sock.to_string_lossy()
        }));
        assert!(args.windows(2).any(|w| {
            w[0] == "--loopback-forward"
                && w[1] == format!("18787={}", canon_sock.to_string_lossy())
        }));

        // Missing helper binary fails closed for pinned loopback.
        let no_helper = Confinement {
            helper_binary: None,
            ..base.clone()
        };
        assert!(wrap_with_bin(
            &no_helper,
            Path::new("/bin/true"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .is_err());

        // Missing socket fails closed for pinned loopback.
        let bad_sock = Confinement {
            pinned_loopback: vec![crate::confinement::PinnedLoopbackEndpoint {
                port: 18787,
                socket_path: Some(session.join("missing.sock")),
            }],
            ..base.clone()
        };
        assert!(wrap_with_bin(
            &bad_sock,
            Path::new("/bin/true"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .is_err());

        // Directory or dangling-symlink overlay target fails closed.
        let dir_overlay = Confinement {
            readonly_file_overlays: vec![(stub.clone(), backups.clone())],
            ..base.clone()
        };
        assert!(wrap_with_bin(
            &dir_overlay,
            Path::new("/bin/true"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .is_err());

        // Symlinked `.claude.json` pointing to a regular file canonicalizes cleanly to its target.
        #[cfg(unix)]
        {
            let dotfile = td.path().join("dotfiles/claude.json");
            std::fs::create_dir_all(dotfile.parent().unwrap()).unwrap();
            std::fs::write(&dotfile, r#"{"primaryApiKey":"dot-secret"}"#).unwrap();
            let link_claude_json = home.join(".claude-link.json");
            std::os::unix::fs::symlink(&dotfile, &link_claude_json).unwrap();
            let symlink_overlay = Confinement {
                readonly_file_overlays: vec![(stub.clone(), link_claude_json)],
                ..base
            };
            let wrapped_sym = wrap_with_bin(
                &symlink_overlay,
                Path::new("/bin/true"),
                &[],
                DevProcMode::FreshDevProc,
                PathBuf::from("/usr/bin/bwrap"),
            )
            .unwrap();
            let canon_dotfile = std::fs::canonicalize(&dotfile).unwrap();
            assert!(wrapped_sym.args.windows(3).any(|w| {
                w[0] == "--ro-bind"
                    && w[1] == canon_stub.to_string_lossy()
                    && w[2] == canon_dotfile.to_string_lossy()
            }));
        }
    }

    /// A directory entry reaches the sandbox with its trailing separator, as the provider
    /// catalog's directory entries do, and an absent one binds a directory placeholder; the
    /// same names unmarked bind file placeholders.
    #[test]
    fn absent_codex_protected_dirs_bind_rodir_placeholders_not_regular_files() {
        let td = tempfile::tempdir().unwrap();
        let tree = td.path().join("tree");
        let home = td.path().join("home");
        let codex = home.join(".codex");
        let sess = td.path().join("sess");
        let markers = td.path().join("markers");
        for d in [&tree, &codex, &sess, &markers] {
            std::fs::create_dir_all(d).unwrap();
        }
        let absent_dirs: Vec<PathBuf> = ["rules", "plugins", "memories", "agents", "hooks", "ipc"]
            .into_iter()
            .map(|name| codex.join(name).join(""))
            .collect();
        let mut env = BTreeMap::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), codex.clone()],
            protected: absent_dirs.clone(),
            unreadable: Vec::new(),
            readable: vec![codex.clone()],
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            session_dir: Some(sess),
            cache_templates: None,
            tools_home: None,
            marker_dir: Some(markers),
            external: false,
            helper_binary: None,
        };
        let wrapped = wrap_with_bin(
            &conf,
            Path::new("/bin/true"),
            &[],
            DevProcMode::FreshDevProc,
            PathBuf::from("/usr/bin/bwrap"),
        )
        .unwrap();
        let canon_codex = std::fs::canonicalize(&codex).unwrap();
        for name in ["rules", "plugins", "memories", "agents", "hooks", "ipc"] {
            let target = canon_codex.join(name);
            let target_str = target.to_string_lossy();
            let ro_bind = wrapped
                .args
                .windows(3)
                .find(|w| w[0] == "--ro-bind" && w[2] == target_str)
                .unwrap_or_else(|| {
                    panic!(
                        "expected --ro-bind for absent protected dir {name}, args={:?}",
                        wrapped.args
                    )
                });
            assert!(
                ro_bind[1].contains(".yunta-bwrap-rodir-"),
                "absent dir {name} must bind .yunta-bwrap-rodir-* placeholder, got {}",
                ro_bind[1]
            );
            assert!(
                !ro_bind[1].contains(".yunta-bwrap-ro-"),
                "absent dir {name} must not bind regular file placeholder: {}",
                ro_bind[1]
            );
        }
    }
}
