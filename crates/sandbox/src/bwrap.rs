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
    canonicalize_best_effort, intermediate_ancestors, verify_no_protected_symlink_escapes,
    Confinement, Network, ProxyEndpoint, SandboxBackend, SandboxError, WrappedCommand,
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
    verify_no_protected_symlink_escapes(confinement)?;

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
        .filter(|p| !is_wildcard_path(p))
        .map(|p| canonicalize_best_effort(p))
        .collect();
    let canon_writable: Vec<PathBuf> = confinement
        .writable
        .iter()
        .filter(|p| !is_wildcard_path(p))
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
        Writable(PathBuf),
        PinnedAncestor(PathBuf),
        ProtectedExisting(PathBuf),
        ProtectedPlaceholder {
            placeholder: PathBuf,
            target: PathBuf,
        },
        UnreadableDir(PathBuf),
        UnreadableFile(PathBuf),
    }

    impl MountOp {
        fn target(&self) -> &Path {
            match self {
                Self::Readable(p)
                | Self::Writable(p)
                | Self::PinnedAncestor(p)
                | Self::ProtectedExisting(p)
                | Self::UnreadableDir(p)
                | Self::UnreadableFile(p) => p,
                Self::ProtectedPlaceholder { target, .. } => target,
            }
        }

        fn priority(&self) -> u8 {
            match self {
                Self::Readable(_) => 0,
                Self::Writable(_) => 1,
                Self::PinnedAncestor(_) => 2,
                Self::ProtectedExisting(_) | Self::ProtectedPlaceholder { .. } => 3,
                Self::UnreadableDir(_) | Self::UnreadableFile(_) => 4,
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
    for r in &canon_readable {
        if !r.exists() {
            continue;
        }
        // Skip redundant deeper read-only binds inside an enclosing writable root (unless an
        // unreadable mount sits in between), so deeper readable paths inside a writable root
        // stay writable rather than turning read-only.
        let covered_writable = canon_writable.iter().any(|w| {
            r.starts_with(w)
                && r != w
                && !canon_unreadable
                    .iter()
                    .any(|u| r.starts_with(u) && u.starts_with(w) && u != w)
        });
        if !covered_writable {
            ops.push(MountOp::Readable(r.clone()));
        }
    }
    for w in &canon_writable {
        if w.exists() {
            ops.push(MountOp::Writable(w.clone()));
        }
    }

    // Bind existing protected paths strictly inside existing writable roots (paths outside
    // writable roots are already read-only under `--ro-bind / /`) and never punch a read
    // hole through a deeper `unreadable` mask. For absent protected paths inside any writable
    // root (worktree or writable `$HOME` provider state dirs), bind a fresh exclusive `0444`
    // file or `0555` empty directory placeholder so agents cannot plant protected files or hit
    // `ENOTDIR` on protected skill directories.
    let mut pinned_ancestors: BTreeSet<PathBuf> = BTreeSet::new();
    let mut ro_file_placeholder: Option<PathBuf> = None;
    let mut ro_dir_placeholder: Option<PathBuf> = None;
    for p in &confinement.protected {
        let canon = canonicalize_best_effort(p);
        let Some(enclosing_writable) = existing_writable_dirs
            .iter()
            .filter(|w| canon.starts_with(w) && canon != **w)
            .max_by_key(|w| w.components().count())
        else {
            continue;
        };
        let shadowed_by_unreadable = canon_unreadable.iter().any(|u| {
            u.starts_with(enclosing_writable)
                && u != enclosing_writable
                && canon.starts_with(u)
                && canon != *u
        });
        if shadowed_by_unreadable {
            continue;
        }
        if canon.exists() {
            for anc in intermediate_ancestors(enclosing_writable, &canon) {
                if std::fs::symlink_metadata(&anc)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
                {
                    pinned_ancestors.insert(anc);
                }
            }
            ops.push(MountOp::ProtectedExisting(canon));
        } else {
            // Ensure missing intermediate ancestor dirs exist and are pinned atomically under
            // the marker registry so concurrent sessions share refcounts and cannot race on
            // `create_dir` or premature `remove_dir`.
            for anc in intermediate_ancestors(enclosing_writable, &canon) {
                ensure_pinned_ancestor_dir(&anc, &mut rollback_guard)?;
                pinned_ancestors.insert(anc);
            }
            let placeholder = if is_absent_protected_dir(p) {
                if ro_dir_placeholder.is_none() {
                    let ph = create_ephemeral_ro_dir_placeholder(canon_session_dir.as_deref())?;
                    register_absent_mountpoint(&ph);
                    rollback_guard.markers.push(ph.clone());
                    if existing_writable_dirs.iter().any(|w| ph.starts_with(w)) {
                        ops.push(MountOp::ProtectedExisting(ph.clone()));
                    }
                    ro_dir_placeholder = Some(ph);
                }
                ro_dir_placeholder.clone()
            } else {
                if ro_file_placeholder.is_none() {
                    let ph = create_ephemeral_ro_placeholder(canon_session_dir.as_deref())?;
                    register_absent_mountpoint(&ph);
                    rollback_guard.markers.push(ph.clone());
                    if existing_writable_dirs.iter().any(|w| ph.starts_with(w)) {
                        ops.push(MountOp::ProtectedExisting(ph.clone()));
                    }
                    ro_file_placeholder = Some(ph);
                }
                ro_file_placeholder.clone()
            };
            if let Some(placeholder) = placeholder {
                register_absent_mountpoint(&canon);
                rollback_guard.markers.push(canon.clone());
                ops.push(MountOp::ProtectedPlaceholder {
                    placeholder,
                    target: canon,
                });
            }
        }
    }

    // Persist a crash-recovery marker manifest inside `session_dir` when absent-path markers
    // were allocated so daemon restart can sweep empty leftover files/dirs after `SIGKILL`.
    if !rollback_guard.is_empty() {
        if let Some(ref sd) = canon_session_dir {
            if std::fs::symlink_metadata(sd)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            {
                let manifest = write_marker_manifest(sd, &rollback_guard.snapshot_for_manifest())?;
                register_absent_mountpoint(&manifest);
                rollback_guard.manifest = Some(manifest.clone());
                if existing_writable_dirs
                    .iter()
                    .any(|w| manifest.starts_with(w))
                {
                    ops.push(MountOp::ProtectedExisting(manifest));
                }
            }
        }
    }

    for anc in pinned_ancestors {
        ops.push(MountOp::PinnedAncestor(anc));
    }

    for u in &canon_unreadable {
        if u.is_dir() {
            ops.push(MountOp::UnreadableDir(u.clone()));
        } else if u.is_file() {
            ops.push(MountOp::UnreadableFile(u.clone()));
        }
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
            MountOp::UnreadableDir(p) => {
                bwrap_args.extend(["--tmpfs".to_string(), path_str(&p)]);
            }
            MountOp::UnreadableFile(p) => {
                bwrap_args.extend([
                    "--ro-bind".to_string(),
                    "/dev/null".to_string(),
                    path_str(&p),
                ]);
            }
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

    let cleanup_markers = rollback_guard.into_cleanup_markers();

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
            if star_glob_matches(leaf_pat, name_str) {
                matched.push(canon_parent.join(name));
            }
        }
    }
    matched.sort();
    matched
}

fn star_glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while ti < t.len() {
        if pi < p.len() && p.get(pi) == t.get(ti) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p.get(pi) == Some(&'*') {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p.get(pi) == Some(&'*') {
        pi += 1;
    }
    pi == p.len()
}

fn is_absent_protected_dir(raw: &Path) -> bool {
    let s = raw.to_string_lossy();
    if s.ends_with('/') || s.ends_with(std::path::MAIN_SEPARATOR) {
        return true;
    }
    let Some(name) = raw.file_name().and_then(std::ffi::OsStr::to_str) else {
        return false;
    };
    matches!(
        name,
        ".git" | ".yunta" | ".github" | "skills" | "packages" | "workflows" | "judges" | "spec"
    )
}

const MARKER_MANIFEST_PREFIX: &str = ".yunta-bwrap-markers-";
/// Maximum directory traversal depth under `<data_dir>/r` when sweeping stale crash markers
/// (`r/<short_run>/s/<n>/.yunta-bwrap-markers-*.json` is depth 4).
const MAX_STALE_MARKER_SWEEP_DEPTH: usize = 4;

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

static ACTIVE_MARKERS: OnceLock<Mutex<BTreeMap<PathBuf, usize>>> = OnceLock::new();

fn marker_registry() -> &'static Mutex<BTreeMap<PathBuf, usize>> {
    ACTIVE_MARKERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn register_absent_mountpoint(canon: &Path) {
    if let Ok(mut reg) = marker_registry().lock() {
        let count = reg.entry(canon.to_path_buf()).or_insert(0);
        *count = count.saturating_add(1);
    }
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
    if let Some(count) = reg.get_mut(anc) {
        let meta = std::fs::symlink_metadata(anc)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(SandboxError::ProtectedSymlinkEscape {
                path: anc.to_path_buf(),
                detail:
                    "intermediate ancestor of absent protected path is a symlink or non-directory"
                        .to_string(),
            });
        }
        *count = count.saturating_add(1);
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
            reg.insert(anc.to_path_buf(), 1);
            guard.created_ancestors.push(anc.to_path_buf());
            Ok(())
        }
        Err(e) => Err(SandboxError::Io(e)),
    }
}

/// Maximum attempts to create an exclusive ephemeral read-only placeholder in the temp directory.
const MAX_PLACEHOLDER_CREATE_ATTEMPTS: u64 = 16;

fn next_placeholder_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn resolve_placeholder_parent(session_dir: Option<&Path>) -> PathBuf {
    match session_dir {
        Some(sd)
            if std::fs::symlink_metadata(sd)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir()) =>
        {
            canonicalize_best_effort(sd)
        }
        _ => canonicalize_best_effort(&std::env::temp_dir()),
    }
}

/// Creates a fresh exclusive `0444` empty regular file (`create_new(true)`) to serve as the
/// read-only bind source for absent protected files.
fn create_ephemeral_ro_placeholder(session_dir: Option<&Path>) -> std::io::Result<PathBuf> {
    let parent_dir = resolve_placeholder_parent(session_dir);
    let pid = std::process::id();
    for _ in 0..MAX_PLACEHOLDER_CREATE_ATTEMPTS {
        let seq = next_placeholder_seq();
        let candidate = parent_dir.join(format!(".yunta-bwrap-ro-{pid}-{seq}"));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(_) => {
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
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot allocate exclusive bwrap file placeholder",
    ))
}

/// Creates a fresh exclusive `0555` empty directory (`create_dir`) to serve as the read-only
/// bind source for absent protected directories (such as `~/.codex/skills`).
fn create_ephemeral_ro_dir_placeholder(session_dir: Option<&Path>) -> std::io::Result<PathBuf> {
    let parent_dir = resolve_placeholder_parent(session_dir);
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
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot allocate exclusive bwrap directory placeholder",
    ))
}

fn write_marker_manifest(session_dir: &Path, markers: &[PathBuf]) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let payload = serde_json::to_vec(markers)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let pid = std::process::id();
    for _ in 0..MAX_PLACEHOLDER_CREATE_ATTEMPTS {
        let seq = next_placeholder_seq();
        let candidate = session_dir.join(format!("{MARKER_MANIFEST_PREFIX}{pid}-{seq}.json"));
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

fn remove_empty_marker_if_safe(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.file_type().is_file() && (meta.len() == 0 || is_marker_manifest_path(path)) {
            // best-effort: remove empty protected-path mountpoint, placeholder, or marker manifest.
            let _ = std::fs::remove_file(path);
        } else if meta.file_type().is_dir() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o200 == 0 {
                    // best-effort: restore owner write bit on 0555 directory placeholder before removal.
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
                }
            }
            // best-effort: remove still-empty protected dir mountpoint, dir placeholder, or created ancestor.
            let _ = std::fs::remove_dir(path);
        }
    }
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
        Some(count) if *count > 1 => {
            *count -= 1;
            false
        }
        Some(_) => {
            reg.remove(path);
            true
        }
        None => false,
    };
    if should_remove {
        remove_empty_marker_if_safe(path);
    }
}

/// Sweeps stale `bwrap` absent-path marker manifests left under `<data_dir>/r` by an
/// earlier crashed daemon (`SIGKILL`), removing only recorded 0-byte files and still-empty
/// directories that are not referenced by any live session in this process.
pub fn sweep_stale_markers(data_dir: &Path) -> usize {
    let runs_root = data_dir.join("r");
    if !std::fs::symlink_metadata(&runs_root)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return 0;
    }
    let mut manifests = Vec::new();
    collect_marker_manifests(&runs_root, 0, &mut manifests);
    let mut swept = 0usize;
    let Ok(reg) = marker_registry().lock() else {
        return 0;
    };
    for manifest in manifests {
        if reg.contains_key(&manifest) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&manifest) {
            if let Ok(paths) = serde_json::from_slice::<Vec<PathBuf>>(&bytes) {
                for p in paths {
                    if !reg.contains_key(&p) {
                        remove_empty_marker_if_safe(&p);
                        swept = swept.saturating_add(1);
                    }
                }
            }
        }
        remove_empty_marker_if_safe(&manifest);
    }
    swept
}

fn collect_marker_manifests(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_STALE_MARKER_SWEEP_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_file() && is_marker_manifest_path(&path) {
            out.push(path);
        } else if meta.file_type().is_dir() && depth < MAX_STALE_MARKER_SWEEP_DEPTH {
            collect_marker_manifests(&path, depth + 1, out);
        }
    }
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
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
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
    fn absent_protected_paths_use_ephemeral_ro_placeholder_without_creating_host_zero_mode_markers()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let home_codex = tmp.path().join("home/.codex");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&home_codex).expect("codex");
        let absent_tree = tree.join("AGENTS.md");
        let absent_nested = tree.join(".github/workflows/ci.yml");
        let absent_home_hooks = home_codex.join("hooks.json");
        let absent_home_skills = home_codex.join("skills");
        assert!(!absent_tree.exists());
        assert!(!absent_home_hooks.exists());
        assert!(!absent_home_skills.exists());

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), home_codex.clone()],
            protected: vec![
                absent_tree.clone(),
                absent_nested.clone(),
                absent_home_hooks.clone(),
                absent_home_skills.clone(),
            ],
            unreadable: Vec::new(),
            readable: vec![tree.clone(), home_codex.clone()],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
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

        let w2 = wrap_with_bin(
            &conf,
            Path::new("/bin/sh"),
            &[],
            DevProcMode::FreshDevProc,
            bwrap_bin,
        )
        .expect("wrap 2");

        // Simulate empty mountpoints created by bwrap at runtime; first release keeps all
        // mountpoints AND nested `.github/workflows` ancestor dirs alive while w2 still lives.
        std::fs::write(&absent_tree, "").unwrap();
        std::fs::write(&absent_nested, "").unwrap();
        std::fs::write(&absent_home_hooks, "").unwrap();
        std::fs::create_dir(&absent_home_skills).unwrap();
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
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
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
    }

    #[test]
    fn wrap_error_rolls_back_created_markers_and_expands_unreadable_leaf_globs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let sess = tmp.path().join("r/run1/s/1");
        let cfg_dir = tmp.path().join("home/.config");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&sess).expect("sess");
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
            env_endpoints: vec![crate::confinement::EnvEndpoint {
                service: "pg".to_string(),
                socket_path: sock,
                loopback_port: None,
            }],
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(sess.clone()),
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
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(sess.clone()),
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

        // 3. Stale crash-recovery sweep removes recorded 0-byte files & empty dirs, never non-empty files.
        let stale_empty = tmp.path().join("stale-hooks.json");
        let stale_nonempty = tmp.path().join("user-hooks.json");
        let stale_dir = tmp.path().join("stale-skills");
        std::fs::write(&stale_empty, "").unwrap();
        std::fs::write(&stale_nonempty, "{\"keep\":true}").unwrap();
        std::fs::create_dir(&stale_dir).unwrap();
        let manifest = write_marker_manifest(
            &sess,
            &[
                stale_empty.clone(),
                stale_nonempty.clone(),
                stale_dir.clone(),
            ],
        )
        .expect("manifest");
        assert!(sweep_stale_markers(tmp.path()) >= 3);
        assert!(!stale_empty.exists());
        assert!(!stale_dir.exists());
        assert!(!manifest.exists());
        assert!(
            stale_nonempty.exists(),
            "stale sweep must never delete a non-empty user file"
        );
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
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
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
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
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
            denied_loopback_ports: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(session.clone()),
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
