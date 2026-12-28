//! Data-driven operating-system confinement specification (`Confinement`) and backend selection.
//!
//! `yunta-sandbox` knows nothing about runs, workflows, or providers: it enforces
//! whatever [`Confinement`] data it is given and refuses to run unwrapped unless
//! `external: true` was explicitly declared in the machine layer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use path_clean::PathClean;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use yunta_domain::id::{ByteSize, DurationSpec};
use yunta_domain::launch::SandboxBackend;

use crate::host_paths::HostPaths;
use crate::sight::Sight;
use crate::tools_home::ToolsHome;

/// What the HTTP clients of a box do not ask the proxy for: this machine, by its name and its
/// addresses. Python compares the last one with its brackets, as a URL has it.
pub const WITHOUT_THE_PROXY: &str = "localhost,127.0.0.1,::1,[::1]";

/// Local seed and lifetime policy for private tool directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheTemplates {
    /// Agent sessions use unique paths inside their scratch directory.
    Session(PathBuf),
    /// Sequential commands in one checkout can reuse paths, never contents.
    Command(PathBuf),
}

/// Network egress configuration inside a confined session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Network {
    /// Zero network access (no proxy, no external hosts).
    None,
    /// All outbound HTTP/HTTPS traffic routes through a per-session authenticated proxy.
    Proxy(ProxyEndpoint),
}

/// Endpoint of a per-session egress proxy. Its `Debug` prints where the proxy listens and never
/// the token, which is the session's only key to the network.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum ProxyEndpoint {
    /// Loopback TCP proxy on `127.0.0.1:<port>` (macOS Seatbelt allows `localhost:<port>`).
    LoopbackTcp { port: u16, token: String },
    /// Host Unix domain socket mounted inside Linux `--unshare-net` and exposed via `sandbox-helper`.
    UnixSocket { socket_path: PathBuf, token: String },
}

impl std::fmt::Debug for ProxyEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LoopbackTcp { port, token: _ } => f
                .debug_struct("LoopbackTcp")
                .field("port", port)
                .field("token", &"<redacted>")
                .finish(),
            Self::UnixSocket {
                socket_path,
                token: _,
            } => f
                .debug_struct("UnixSocket")
                .field("socket_path", socket_path)
                .field("token", &"<redacted>")
                .finish(),
        }
    }
}

/// Dedicated forwarder endpoint for one declared ephemeral environment service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvEndpoint {
    pub service: String,
    pub socket_path: PathBuf,
    pub loopback_port: Option<u16>,
}

/// Pinned host loopback endpoint allowed for a configured local provider gateway.
///
/// On macOS Seatbelt, `port` emits an exact `(allow network-outbound (remote ip "localhost:<port>"))`
/// rule (never bypassing [`Confinement::denied_loopback_ports`]). On Linux `bwrap --unshare-net`,
/// `socket_path` names the host [`crate::loopback_bridge::LoopbackBridge`] Unix socket bridged by
/// `yunta sandbox-helper` onto the matching loopback port inside the namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedLoopbackEndpoint {
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<PathBuf>,
}

/// Resource limits enforced by the session watchdog.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResourceLimits {
    pub idle: Option<DurationSpec>,
    pub wall: Option<DurationSpec>,
    pub memory: Option<ByteSize>,
    pub processes: Option<u32>,
}

/// A file the process may replace atomically: it writes a sibling temporary file and renames it
/// over the target. Not `writable`: nothing else in the directory is reachable, and the target
/// stays a regular file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceableFile {
    pub target: PathBuf,
    /// Leaf glob of the sibling temporary files, in `target`'s directory.
    pub temporary: PathBuf,
}

/// Something of this machine, outside the box, that a person lets its programs use. It acts from
/// outside, so what it does for them there has no limit but its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemPart {
    /// The Unix socket of another program, or a device.
    Path(PathBuf),
    /// A service or a driver of macOS. One that ends in `*` is every name that starts so.
    Name(String),
}

impl std::fmt::Display for SystemPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(path) => write!(f, "{}", path.display()),
            Self::Name(name) => f.write_str(name),
        }
    }
}

/// Complete declarative confinement specification enforced for one child process tree. Its
/// `Debug` prints the keys of `env` and none of its values, which carry secrets and run tokens.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confinement {
    /// Session working directory (typically a worktree or temp directory).
    pub tree: PathBuf,
    /// Only paths the process may write to. Lock files go here.
    pub writable: Vec<PathBuf>,
    /// Files the process may replace through a sibling temporary file. Only backends whose
    /// [`SandboxBackend::replaces_files`] is `true` accept a non-empty list.
    #[serde(default)]
    pub replaceable: Vec<ReplaceableFile>,
    /// Read-only paths carved out inside `writable` (`.git`, `.yunta/`, `judges`, `spec`, etc.).
    pub protected: Vec<PathBuf>,
    /// Unreadable directories or files (user `$HOME`, Yunta data dir, checkout, etc.).
    pub unreadable: Vec<PathBuf>,
    /// Explicitly readable paths carved back in inside `unreadable`.
    pub readable: Vec<PathBuf>,
    /// Network policy (`None` or authenticated per-session proxy).
    pub network: Network,
    /// Explicit Unix domain sockets reachable from inside the box.
    pub sockets: Vec<PathBuf>,
    /// What else of this machine its programs use, as `permissions.system.allow` says.
    #[serde(default)]
    pub system: Vec<SystemPart>,
    /// Dedicated forwarders for ephemeral environment services.
    pub env_endpoints: Vec<EnvEndpoint>,
    /// Complete fresh environment passed to the child (never inherits daemon env).
    pub env: BTreeMap<String, String>,
    /// Watchdog limits.
    pub limits: ResourceLimits,
    /// The box starts servers on the ports of this machine and connects to them: a step whose
    /// tests do, or a CLI that talks to itself so (Antigravity). On macOS every box shares the
    /// ports, so without it they are closed, and with it so are those already in use. A box of
    /// Linux has ports of its own, and this changes nothing there.
    pub loopback_ipc: bool,
    /// Loopback TCP ports explicitly denied even when [`Self::loopback_ipc`] is enabled
    /// (for example the daemon's own local web server and other runs' Compose forwarders).
    #[serde(default)]
    pub denied_loopback_ports: Vec<u16>,
    /// Exact pinned host loopback ports allowed for local provider gateways.
    #[serde(default)]
    pub pinned_loopback: Vec<PinnedLoopbackEndpoint>,
    /// Read-only `(source_regular_file, target_path)` file overlays mounted on Linux `bwrap`
    /// with highest priority (for example binding a `{}` stub over an existing host `.claude.json`).
    #[serde(default)]
    pub readonly_file_overlays: Vec<(PathBuf, PathBuf)>,
    /// Explicit machine-layer declaration that an outer VM/container confines Yunta.
    pub external: bool,
    /// Optional path to `yunta` binary for Linux `sandbox-helper` wrapping.
    pub helper_binary: Option<PathBuf>,
    /// Optional per-session scratch directory guaranteed readable even beneath an unreadable `data_dir`.
    #[serde(default)]
    pub session_dir: Option<PathBuf>,
    /// Local operator seed directory. Never accepted over the wire.
    #[serde(skip)]
    pub cache_templates: Option<CacheTemplates>,
    /// The home that the tools find in the place of the person's. `None` in a box that hides no
    /// home, where they find that one.
    #[serde(default)]
    pub tools_home: Option<ToolsHome>,
    /// Optional daemon-private directory (never exposed in `writable` or `readable`, typically
    /// `<data_dir>/bwrap-markers`) used on Linux `bwrap` to hold ephemeral read-only placeholders
    /// and crash-recovery marker manifests.
    #[serde(default)]
    pub marker_dir: Option<PathBuf>,
}

impl std::fmt::Debug for Confinement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            tree,
            writable,
            replaceable,
            protected,
            unreadable,
            readable,
            network,
            sockets,
            system,
            env_endpoints,
            env,
            limits,
            loopback_ipc,
            denied_loopback_ports,
            pinned_loopback,
            readonly_file_overlays,
            external,
            helper_binary,
            session_dir,
            cache_templates,
            tools_home,
            marker_dir,
        } = self;
        f.debug_struct("Confinement")
            .field("tree", tree)
            .field("writable", writable)
            .field("replaceable", replaceable)
            .field("protected", protected)
            .field("unreadable", unreadable)
            .field("readable", readable)
            .field("network", network)
            .field("sockets", sockets)
            .field("system", system)
            .field("env_endpoints", env_endpoints)
            .field("env", &env.keys().collect::<Vec<_>>())
            .field("limits", limits)
            .field("loopback_ipc", loopback_ipc)
            .field("denied_loopback_ports", denied_loopback_ports)
            .field("pinned_loopback", pinned_loopback)
            .field("readonly_file_overlays", readonly_file_overlays)
            .field("external", external)
            .field("helper_binary", helper_binary)
            .field("session_dir", session_dir)
            .field("cache_templates", cache_templates)
            .field("tools_home", tools_home)
            .field("marker_dir", marker_dir)
            .finish()
    }
}

impl Confinement {
    /// What the log of macOS calls this box: the mark that each of its processes carries.
    #[must_use]
    pub fn name(&self) -> &str {
        self.env
            .get("YUNTA_SESSION")
            .map_or("yunta", String::as_str)
    }

    /// Where the commands of this box write, as a phrase for whoever reads its rules.
    #[must_use]
    pub fn places_it_writes(&self) -> &'static str {
        let in_the_tree = self.writable.contains(&self.tree);
        match (in_the_tree, self.tools_home.is_some()) {
            (true, true) => "in the worktree, `$HOME` and `$TMPDIR`",
            (true, false) => "in the worktree and `$TMPDIR`",
            (false, true) => "in `$HOME` and `$TMPDIR`, and not in the worktree",
            (false, false) => "in `$TMPDIR`, and not in the worktree",
        }
    }

    /// The sockets and the devices of `system`, by the names that the person gives them.
    fn named_of_the_system(&self) -> impl Iterator<Item = &PathBuf> {
        self.system.iter().filter_map(|part| match part {
            SystemPart::Path(path) => Some(path),
            SystemPart::Name(_) => None,
        })
    }

    /// The sockets and the devices of `system`, each at the place where its links lead.
    pub(crate) fn system_paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.named_of_the_system()
            .map(|path| canonicalize_best_effort(path))
    }

    /// What this box is given by name: the sockets of its session, of the services around it and of
    /// its proxy, and the sockets and devices that a person lets it use.
    pub(crate) fn named_places(&self) -> BTreeSet<PathBuf> {
        let of_services = self.env_endpoints.iter().map(|ep| &ep.socket_path);
        let of_ports = self.pinned_loopback.iter().flat_map(|ep| &ep.socket_path);
        let of_the_proxy = match &self.network {
            Network::Proxy(ProxyEndpoint::UnixSocket { socket_path, .. }) => Some(socket_path),
            _ => None,
        };
        self.sockets
            .iter()
            .chain(of_services)
            .chain(of_ports)
            .chain(of_the_proxy)
            .map(|socket| canonicalize_best_effort(socket))
            .chain(self.system_paths())
            .collect()
    }

    /// The links between the names of what this box shows and the places where it is. A program
    /// goes by the name, so it finds nothing where the box hides one of them.
    pub(crate) fn links_to_what_it_shows(&self) -> BTreeSet<PathBuf> {
        let sight = Sight::of(self);
        self.readable
            .iter()
            .chain(self.named_of_the_system())
            .filter(|path| !sight.hides(path))
            .flat_map(|path| links_followed(path))
            .map(|link| in_its_folder(&link))
            .collect()
    }

    /// Whether its programs start servers and reach them at `localhost`.
    #[must_use]
    pub fn starts_servers(&self) -> bool {
        self.loopback_ipc
            || SandboxBackend::on_host(self.external)
                .is_some_and(SandboxBackend::has_ports_of_its_own)
    }

    /// The variables of the commands that run in this box: its own process when it is a command,
    /// and the ones that the CLI of an agent starts, which keeps the home of the person for
    /// itself. They name the home of the tools, and keep an HTTP client from asking the proxy for
    /// a server of this machine, which the proxy never opens. What the box has already, or a cache
    /// template gives it, stays as it is.
    #[must_use]
    pub fn variables_of_commands(&self) -> BTreeMap<String, String> {
        let templates = match &self.cache_templates {
            Some(CacheTemplates::Session(folder) | CacheTemplates::Command(folder)) => Some(folder),
            None => None,
        };
        let given = |name: &str| {
            self.env.contains_key(name) || templates.is_some_and(|dir| dir.join(name).is_dir())
        };
        let mut variables: BTreeMap<String, String> = self
            .tools_home
            .iter()
            .filter(|_| !self.external)
            .flat_map(|home| home.variables(given))
            .map(|(name, path)| (name, path.to_string_lossy().into_owned()))
            .collect();
        if self.starts_servers() && self.network != Network::None {
            for name in ["NO_PROXY", "no_proxy"] {
                variables.insert(name.to_string(), WITHOUT_THE_PROXY.to_string());
            }
        }
        variables
    }
}

/// Command line prepared to launch a confined process. Its `Debug` prints the environment's keys
/// and the number of options and arguments: the values, and on Linux the options that pass them to
/// the sandbox, hold the session's secrets.
pub struct WrappedCommand {
    /// What was made on the disk for this process alone, and goes with it.
    pub(crate) belongings: Vec<Box<dyn std::any::Any + Send + Sync>>,
    pub program: PathBuf,
    /// The options of `bwrap`, which it reads from a descriptor before `args`: the variables of the
    /// box are among them, and any account of the machine reads the arguments of a process. Empty
    /// for any other program.
    pub options: Vec<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub backend: SandboxBackend,
    /// Marker files created for absent protected paths (cleaned up on session drop).
    pub cleanup_markers: Vec<PathBuf>,
}

impl std::fmt::Debug for WrappedCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            belongings: _,
            program,
            options,
            args,
            env,
            cwd,
            backend,
            cleanup_markers,
        } = self;
        f.debug_struct("WrappedCommand")
            .field("program", program)
            .field("options", &options.len())
            .field("args", &args.len())
            .field("env", &env.keys().collect::<Vec<_>>())
            .field("cwd", cwd)
            .field("backend", backend)
            .field("cleanup_markers", cleanup_markers)
            .finish_non_exhaustive()
    }
}

/// Error returned when confinement cannot be built, verified, or enforced.
#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox unavailable ({backend}): {reason}; remediation: {remediation}")]
    Unavailable {
        backend: &'static str,
        reason: String,
        remediation: String,
    },
    #[error("protected path `{path}` has {nlink} hard links; remove aliases before running")]
    HardlinkAlias { path: PathBuf, nlink: u64 },
    #[error("protected path `{path}` traverses or targets an unsafe symlink: {detail}; replace the symlink with a regular file or directory copy, or move it outside the writable root")]
    ProtectedSymlinkEscape { path: PathBuf, detail: String },
    #[error("`{list}` entry `{path}` contains `*`, which no sandbox backend matches there; list each path")]
    WildcardPath { list: &'static str, path: PathBuf },
    #[error("`permissions.system.allow` names `{path}`, which is neither a socket nor a device; `permissions.read.allow` opens files")]
    NotOfTheSystem { path: PathBuf },
    #[error("replaceable file `{target}` names its temporary files `{temporary}`, which is not a leaf glob in the target's own directory")]
    ReplaceableTemporaryNotSibling { target: PathBuf, temporary: PathBuf },
    #[error("writable entry `{path}` passes through a symbolic link inside another writable entry, where an earlier launch could have planted it; grant the path the link points at instead, or remove the link")]
    NestedWritableLink { path: PathBuf },
    #[error("{backend} cannot let a process replace `{target}` by renaming a sibling over it; grant the file as writable instead")]
    ReplaceableFileUnsupported {
        backend: &'static str,
        target: PathBuf,
    },
    #[error("proxy error: {0}")]
    Proxy(String),
    #[error("process error: {0}")]
    Process(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// `path` in its folder by the name that the disk has for it. For what is not followed: a link that
/// is itself the matter, or a leaf glob.
pub(crate) fn in_its_folder(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => canonicalize_best_effort(folder).join(name),
        _ => path.to_path_buf(),
    }
}

/// Canonicalizes `path` through its longest existing ancestor so symlinked roots
/// (such as `/var` -> `/private/var` on macOS) match OS kernel path checks even when
/// the leaf path does not yet exist. Equal paths have one answer, however each is written.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    // Linux finds no file under a name that ends in `/`, and no system under one that `./` makes
    // too long. A link to that file would pass for a path that does not exist yet.
    let path: PathBuf = path.components().collect();
    if let Ok(canon) = std::fs::canonicalize(&path) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut curr = path.clone();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&curr) {
            let mut out = canon;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return normalize_lexical(&out);
        }
        let Some(name) = curr.file_name().map(std::ffi::OsStr::to_os_string) else {
            return normalize_lexical(&path);
        };
        suffix.push(name);
        if !curr.pop() {
            return normalize_lexical(&path);
        }
    }
}

/// Normalizes `.` and `..` lexically without touching the filesystem, preserving
/// leading `..` segments on relative paths (`../foo` stays `../foo`).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    path.clean()
}

/// Returns every ancestor directory strictly between `root` (exclusive) and `target` (exclusive),
/// ordered shallowest to deepest, so backends can pin them against `rename` bypasses.
pub fn intermediate_ancestors(root: &Path, target: &Path) -> Vec<PathBuf> {
    let canon_root = canonicalize_best_effort(root);
    let canon_target = canonicalize_best_effort(target);
    let Ok(rel) = canon_target.strip_prefix(&canon_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut acc = canon_root;
    let parts: Vec<_> = rel.components().collect();
    if parts.len() <= 1 {
        return out;
    }
    for comp in parts.iter().take(parts.len() - 1) {
        acc.push(comp.as_os_str());
        out.push(acc.clone());
    }
    out
}

/// Returns every ancestor directory strictly between `root` (exclusive) and `target` (exclusive)
/// without following a symlink at `target`'s final path component, so macOS Seatbelt pins
/// parent directories of nested in-tree symlinks (for example `tree/sub/CLAUDE.md -> ../notes.md`)
/// against `rename` bypasses.
pub(crate) fn intermediate_ancestors_preserving_leaf(root: &Path, target: &Path) -> Vec<PathBuf> {
    let canon_root = canonicalize_best_effort(root);
    let lexical_target = canonicalize_parent_preserving_leaf(target);
    let Ok(rel) = lexical_target.strip_prefix(&canon_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut acc = canon_root;
    let parts: Vec<_> = rel.components().collect();
    if parts.len() <= 1 {
        return out;
    }
    for comp in parts.iter().take(parts.len() - 1) {
        acc.push(comp.as_os_str());
        out.push(acc.clone());
    }
    out
}

/// Canonicalizes `path`'s parent directory while keeping the final path component literal: a
/// symlinked protected entry is denied at its lexical location too, and a path granted where it
/// stands is never resolved through a link at its own name.
pub fn canonicalize_parent_preserving_leaf(path: &Path) -> PathBuf {
    let norm = normalize_lexical(path);
    match (norm.parent(), norm.file_name()) {
        (Some(parent), Some(leaf)) if !parent.as_os_str().is_empty() => {
            canonicalize_best_effort(parent).join(leaf)
        }
        _ => canonicalize_best_effort(&norm),
    }
}

fn relative_path_within_root(root: &Path, canon_root: &Path, target: &Path) -> Option<PathBuf> {
    let norm_target = normalize_lexical(target);
    let norm_root = normalize_lexical(root);
    if let Ok(rel) = norm_target.strip_prefix(&norm_root) {
        return (!rel.as_os_str().is_empty()).then(|| rel.to_path_buf());
    }
    if let Ok(rel) = norm_target.strip_prefix(canon_root) {
        return (!rel.as_os_str().is_empty()).then(|| rel.to_path_buf());
    }
    // Resolve symlinked host ancestors (such as `/var` -> `/private/var` on macOS)
    // without following any symlink inside `root`.
    let mut prefix = PathBuf::new();
    let comps: Vec<_> = norm_target.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        prefix.push(comp.as_os_str());
        if std::fs::canonicalize(&prefix).ok().as_deref() == Some(canon_root) {
            let mut rel = PathBuf::new();
            for tail in comps.iter().skip(idx + 1) {
                rel.push(tail.as_os_str());
            }
            return (!rel.as_os_str().is_empty()).then_some(rel);
        }
    }
    None
}

/// Verifies that no protected path inside `confinement.tree` or any `confinement.writable`
/// root traverses a symlinked intermediate ancestor, is a dangling symlink, or resolves via
/// a symlink to a target outside its enclosing root.
pub fn verify_no_protected_symlink_escapes(confinement: &Confinement) -> Result<(), SandboxError> {
    verify_protected_links_stay_inside(
        std::iter::once(confinement.tree.as_path())
            .chain(confinement.writable.iter().map(PathBuf::as_path)),
        &confinement.protected,
    )
}

/// Refuses a protected path that is a symbolic link strictly inside an existing writable
/// directory, the rule Linux `bwrap` adds: `mount(MS_BIND)` follows a link on its target and
/// cannot mount over the link itself, so the CLI could unlink it and put a file of its own there
/// (for example `CLAUDE.md -> AGENTS.md`). The launch value states this refusal before a launch
/// on `bwrap` starts.
///
/// # Errors
///
/// [`SandboxError::ProtectedSymlinkEscape`] naming the first such protected path.
pub fn verify_no_protected_link_in_writable_dir(
    writable: &[PathBuf],
    protected: &[PathBuf],
) -> Result<(), SandboxError> {
    let existing_writable_dirs: Vec<PathBuf> = writable
        .iter()
        .map(|w| canonicalize_best_effort(w))
        .filter(|w| {
            std::fs::symlink_metadata(w)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        })
        .collect();
    for p in protected {
        let lexical = canonicalize_parent_preserving_leaf(p);
        if existing_writable_dirs
            .iter()
            .any(|w| lexical.starts_with(w) && lexical != *w)
            && std::fs::symlink_metadata(&lexical).is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(SandboxError::ProtectedSymlinkEscape {
                path: p.clone(),
                detail: "Linux bubblewrap cannot bind-mount a symlink entry read-only inside a writable root"
                    .to_string(),
            });
        }
    }
    Ok(())
}

/// The rule of [`verify_no_protected_symlink_escapes`] over `roots` (the directories a launch
/// writes) and `protected`, for a caller that decides a launch before its box exists: the
/// launch value states this refusal before a launch starts.
///
/// # Errors
///
/// [`SandboxError::ProtectedSymlinkEscape`] naming the first protected path the rule refuses.
pub fn verify_protected_links_stay_inside<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
    protected: &[PathBuf],
) -> Result<(), SandboxError> {
    let mut roots_seen: Vec<(PathBuf, PathBuf)> = Vec::new();
    for raw in roots {
        if let Ok(canon) = std::fs::canonicalize(raw) {
            if canon.is_dir() && !roots_seen.iter().any(|(_, existing)| existing == &canon) {
                roots_seen.push((raw.to_path_buf(), canon));
            }
        }
    }
    let roots = roots_seen;

    for p in protected {
        let mut best: Option<(&Path, &Path, PathBuf)> = None;
        for (raw_root, canon_root) in &roots {
            if let Some(rel) = relative_path_within_root(raw_root, canon_root, p) {
                let replace = match &best {
                    None => true,
                    Some((_, prev_root, _)) => {
                        canon_root.components().count() > prev_root.components().count()
                    }
                };
                if replace {
                    best = Some((raw_root.as_path(), canon_root.as_path(), rel));
                }
            }
        }
        let Some((raw_root, canon_root, rel)) = best else {
            continue;
        };
        // Reject raw `..` components inside any protected path rooted under a writable tree
        // before lexical normalization can collapse `symlink/../file`, including when `p`
        // names the writable root through a host symlink alias (e.g. `/tmp` -> `/private/tmp`)
        // or case-insensitive spelling.
        if has_raw_parent_dir_under_root(p, raw_root, canon_root) {
            return Err(SandboxError::ProtectedSymlinkEscape {
                path: p.clone(),
                detail: "protected path contains parent-dir traversal".to_string(),
            });
        }

        let comps: Vec<_> = rel.components().collect();
        let mut cur = canon_root.to_path_buf();
        for (idx, comp) in comps.iter().enumerate() {
            match comp {
                std::path::Component::Normal(part) => cur.push(part),
                std::path::Component::CurDir => continue,
                _ => {
                    return Err(SandboxError::ProtectedSymlinkEscape {
                        path: p.clone(),
                        detail: "protected path contains parent-dir or root traversal".to_string(),
                    });
                }
            }
            let is_last = idx + 1 == comps.len();
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        if !is_last {
                            return Err(SandboxError::ProtectedSymlinkEscape {
                                path: p.clone(),
                                detail: format!(
                                    "intermediate ancestor `{}` is a symlink",
                                    cur.display()
                                ),
                            });
                        }
                        // Permit only a direct single-hop in-tree symlink whose raw target stays
                        // strictly inside `canon_root` at every traversal step (without collapsing
                        // `..` lexically first) and traverses zero additional symlinks, rejecting
                        // multi-hop chains, `escape/../target` redirects, and transient `../tree`
                        // exits that could be hijacked on macOS Seatbelt.
                        let link_target = std::fs::read_link(&cur).map_err(|err| {
                            SandboxError::ProtectedSymlinkEscape {
                                path: p.clone(),
                                detail: format!("unreadable symlink: {err}"),
                            }
                        })?;
                        let (mut hop_cur, hop_iter_path): (PathBuf, &Path) =
                            if link_target.is_absolute() {
                                let Ok(stripped) = link_target.strip_prefix(canon_root) else {
                                    return Err(SandboxError::ProtectedSymlinkEscape {
                                        path: p.clone(),
                                        detail: format!(
                                            "symlink hop `{}` escapes root `{}`",
                                            link_target.display(),
                                            canon_root.display()
                                        ),
                                    });
                                };
                                (canon_root.to_path_buf(), stripped)
                            } else {
                                (
                                    cur.parent().unwrap_or(canon_root).to_path_buf(),
                                    link_target.as_path(),
                                )
                            };
                        // Allow leading `..` on relative links (ascending already-pinned ancestors
                        // of `cur`) before descending normal components, but forbid any `..` after
                        // a normal component (or anywhere in an absolute target) so an unpinned
                        // intermediate directory like `dir_a` in `dir_a/../notes.md` cannot be
                        // swapped for a symlink at runtime inside macOS Seatbelt.
                        let mut seen_normal = link_target.is_absolute();
                        for hop_comp in hop_iter_path.components() {
                            match hop_comp {
                                std::path::Component::CurDir => continue,
                                std::path::Component::ParentDir => {
                                    if seen_normal
                                        || hop_cur == canon_root
                                        || !hop_cur.pop()
                                        || !hop_cur.starts_with(canon_root)
                                    {
                                        return Err(SandboxError::ProtectedSymlinkEscape {
                                            path: p.clone(),
                                            detail: format!(
                                                "symlink hop `{}` escapes root `{}` or traverses `..` after a path component",
                                                link_target.display(),
                                                canon_root.display()
                                            ),
                                        });
                                    }
                                    continue;
                                }
                                std::path::Component::Normal(part) => {
                                    seen_normal = true;
                                    hop_cur.push(part);
                                }
                                _ => {
                                    return Err(SandboxError::ProtectedSymlinkEscape {
                                        path: p.clone(),
                                        detail: "symlink hop contains unsupported path component"
                                            .to_string(),
                                    });
                                }
                            }
                            match std::fs::symlink_metadata(&hop_cur) {
                                Ok(hop_meta) if hop_meta.file_type().is_symlink() => {
                                    return Err(SandboxError::ProtectedSymlinkEscape {
                                        path: p.clone(),
                                        detail: format!(
                                            "multi-hop symlink chain via `{}` is forbidden",
                                            hop_cur.display()
                                        ),
                                    });
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    return Err(SandboxError::ProtectedSymlinkEscape {
                                        path: p.clone(),
                                        detail: format!(
                                            "dangling or unreadable symlink hop: {err}"
                                        ),
                                    });
                                }
                            }
                        }
                        let target = std::fs::canonicalize(&cur).map_err(|err| {
                            SandboxError::ProtectedSymlinkEscape {
                                path: p.clone(),
                                detail: format!("dangling or unreadable symlink: {err}"),
                            }
                        })?;
                        if !same_filesystem_entry(&target, &hop_cur)
                            || !target.starts_with(canon_root)
                        {
                            return Err(SandboxError::ProtectedSymlinkEscape {
                                path: p.clone(),
                                detail: format!(
                                    "symlink target `{}` escapes root `{}` or diverges from hop `{}`",
                                    target.display(),
                                    canon_root.display(),
                                    hop_cur.display()
                                ),
                            });
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(SandboxError::Io(e)),
            }
        }
    }
    Ok(())
}

/// Returns `true` if `p` contains a raw `..` component below `raw_root`/`canon_root` (even
/// when `p` refers to the root via a host symlink alias or differing filesystem casing) or
/// uses pre-root `..` traversal while aliasing a writable root.
fn has_raw_parent_dir_under_root(p: &Path, raw_root: &Path, canon_root: &Path) -> bool {
    if !p
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    if let Ok(rel) = p.strip_prefix(raw_root) {
        return rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
    }
    if let Ok(rel) = p.strip_prefix(canon_root) {
        return rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
    }
    // Walk raw leading components of `p` before any `..` to match symlinked or differently-cased
    // root spellings (for example `/tmp/tree/escape/../notes.md` when `canon_root` is
    // `/private/tmp/tree`).
    let mut prefix = PathBuf::new();
    let mut comps = p.components();
    while let Some(comp) = comps.next() {
        if matches!(comp, std::path::Component::ParentDir) {
            // `..` occurred before matching `canon_root`: fail closed rather than normalizing.
            return true;
        }
        prefix.push(comp.as_os_str());
        let matches_root = same_filesystem_entry(&prefix, canon_root)
            || std::fs::canonicalize(&prefix)
                .ok()
                .is_some_and(|c| c == canon_root);
        if matches_root {
            return comps.any(|c| matches!(c, std::path::Component::ParentDir));
        }
    }
    true
}

/// Checks whether `a` and `b` denote the same filesystem entry (falling back to `(dev, ino)`
/// equality on Unix so case-insensitive volumes like macOS APFS accept casing differences in
/// direct single-hop in-tree symlinks while still rejecting any target mismatch).
fn same_filesystem_entry(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    false
}

fn has_wildcard(path: &Path) -> bool {
    path.to_string_lossy().contains('*')
}

/// Whether `path` is a leaf glob: `*` in its final component and nowhere above it.
pub(crate) fn is_leaf_glob(path: &Path) -> bool {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| name.contains('*'))
        && !path.parent().is_some_and(has_wildcard)
}

/// Refuses what no backend can enforce as written: a `*` in `writable` or `readable`, which
/// Seatbelt would read as a literal name and `bwrap` cannot mount, and a [`ReplaceableFile`]
/// whose `temporary` is not a leaf glob beside its `target`. Every backend calls it before
/// building its rules, so no entry is dropped silently.
pub(crate) fn verify_declared_paths(confinement: &Confinement) -> Result<(), SandboxError> {
    for (list, paths) in [
        ("writable", &confinement.writable),
        ("readable", &confinement.readable),
    ] {
        if let Some(path) = paths.iter().find(|path| has_wildcard(path)) {
            return Err(SandboxError::WildcardPath {
                list,
                path: path.clone(),
            });
        }
    }
    if let Some(path) = confinement
        .system_paths()
        .find(|path| is_file_or_folder(path))
    {
        return Err(SandboxError::NotOfTheSystem { path });
    }
    for file in &confinement.replaceable {
        if has_wildcard(&file.target) {
            return Err(SandboxError::WildcardPath {
                list: "replaceable",
                path: file.target.clone(),
            });
        }
        let beside_target = file.temporary.parent().map(normalize_lexical)
            == file.target.parent().map(normalize_lexical);
        if !beside_target || !is_leaf_glob(&file.temporary) {
            return Err(SandboxError::ReplaceableTemporaryNotSibling {
                target: file.target.clone(),
                temporary: file.temporary.clone(),
            });
        }
    }
    Ok(())
}

/// Whether `path` is a file or a folder, and not a socket or a device.
fn is_file_or_folder(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() || meta.is_dir())
}

/// Refuses a writable entry whose path passes through a symbolic link that stands inside a
/// writable entry, at any component, the entry's own name included. A confined process may
/// create or replace anything inside a writable entry, so at one launch it can put a link in
/// place of a directory or a name on another entry's path, and the next launch, which grants an
/// entry by the path it resolves to, would grant whatever the link names.
///
/// An entry is resolved as the kernel resolves it, one component at a time ([`passes_link_inside`]),
/// so each link is judged where it stands: a host ancestor that is a link, as `/var` is on
/// macOS, stands inside no writable entry and is followed. Two paths are resolved for each
/// entry: the entry as written, and the path a backend is given for it
/// ([`canonicalize_best_effort`]). The second differs from what the first resolves to when the
/// entry does not resolve, for a component that does not exist or more links than one lookup
/// follows: it is then a resolved ancestor plus the rest, which the kernel resolves afresh.
///
/// A writable entry counts as the directory that second path leads to, and a directory is known
/// by what it is ([`DirectoryIdentity`]), so a link inside it is seen under every name the
/// directory has: a second mount of it, the data volume's own name for it on macOS, another
/// letter case. Not a directory reached through a mount rooted below a writable entry: no
/// directory above it on that path is the entry. Both backends call it before building their
/// rules.
///
/// # Errors
///
/// [`SandboxError::NestedWritableLink`] naming the first such entry, and [`SandboxError::Io`]
/// when an entry is relative and the working directory it resolves in cannot be read.
pub(crate) fn verify_no_nested_writable_link(writable: &[PathBuf]) -> Result<(), SandboxError> {
    let working_dir = if writable.iter().any(|entry| entry.is_relative()) {
        std::env::current_dir()?
    } else {
        PathBuf::new()
    };
    verify_no_nested_writable_link_from(writable, &working_dir)
}

/// [`verify_no_nested_writable_link`] with the directory a relative entry resolves in.
fn verify_no_nested_writable_link_from(
    writable: &[PathBuf],
    working_dir: &Path,
) -> Result<(), SandboxError> {
    let written: Vec<PathBuf> = writable
        .iter()
        .map(|entry| working_dir.join(entry))
        .collect();
    let granted: Vec<PathBuf> = written
        .iter()
        .map(|entry| canonicalize_best_effort(entry))
        .collect();
    let roots: Vec<DirectoryIdentity> = granted
        .iter()
        .filter_map(|given| DirectoryIdentity::of(given))
        .collect();
    for ((entry, written), given) in writable.iter().zip(&written).zip(&granted) {
        if passes_link_inside(written, &roots) || passes_link_inside(given, &roots) {
            return Err(SandboxError::NestedWritableLink {
                path: entry.clone(),
            });
        }
    }
    Ok(())
}

/// Symbolic links one path resolution follows before it gives up: no fewer than the kernel, which
/// follows 40 on Linux and 32 on macOS, so a path given up on here is one no backend resolves
/// either.
const MAX_LINKS_FOLLOWED: usize = 40;

/// What a directory is, whatever path names it: its device and inode where the platform has
/// them, and its canonical path elsewhere, where no backend confines a process.
///
/// Not a path comparison: one directory has several names that hold no link, as a second mount
/// of it or another letter case on a volume that ignores case.
#[derive(Debug, PartialEq, Eq)]
struct DirectoryIdentity(#[cfg(unix)] (u64, u64), #[cfg(not(unix))] PathBuf);

impl DirectoryIdentity {
    /// The directory `path` leads to, links followed. `None` when it leads to no directory.
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_dir() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self((meta.dev(), meta.ino())))
        }
        #[cfg(not(unix))]
        {
            std::fs::canonicalize(path).ok().map(Self)
        }
    }
}

/// Whether resolving the absolute `path` passes through a symbolic link that stands inside one
/// of `roots`: in such a directory, or in one below it on the way the path takes.
fn passes_link_inside(path: &Path, roots: &[DirectoryIdentity]) -> bool {
    links_followed(path).iter().any(|link| {
        link.ancestors()
            .skip(1)
            .filter_map(DirectoryIdentity::of)
            .any(|above| roots.contains(&above))
    })
}

/// The symbolic links that resolving the absolute `path` passes through, each at the place where it
/// stands, which holds no other link. It resolves as the kernel does: `..` leaves the directory the
/// links before it led to, and a link's target is resolved in the link's place, so a link an alias
/// reaches is found like one the path names. It stops at a component that does not exist, below
/// which there is no link to follow.
fn links_followed(path: &Path) -> Vec<PathBuf> {
    use std::path::Component;

    // Components still to resolve, the next one last.
    let unresolved = |path: &Path| -> Vec<std::ffi::OsString> {
        path.components()
            .rev()
            .map(|part| part.as_os_str().to_os_string())
            .collect()
    };
    let mut pending = unresolved(path);
    // What the components resolved so far name, with no link left in it.
    let mut resolved = PathBuf::new();
    let mut links = Vec::new();
    while let Some(part) = pending.pop() {
        match Path::new(&part).components().next() {
            None | Some(Component::CurDir) => {}
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            // Pushing a root replaces what was resolved, as an absolute link target does.
            Some(Component::Prefix(_) | Component::RootDir) => resolved.push(&part),
            Some(Component::Normal(name)) => {
                let next = resolved.join(name);
                let Ok(meta) = std::fs::symlink_metadata(&next) else {
                    break;
                };
                if !meta.file_type().is_symlink() {
                    resolved = next;
                    continue;
                }
                let target = std::fs::read_link(&next);
                links.push(next);
                let Some(target) = target.ok().filter(|_| links.len() <= MAX_LINKS_FOLLOWED) else {
                    break;
                };
                pending.extend(unresolved(&target));
            }
        }
    }
    links
}

fn protected_paths_within_writable_roots(confinement: &Confinement) -> Vec<PathBuf> {
    let mut roots: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut push_root = |raw: &Path| {
        if raw.as_os_str().is_empty() {
            return;
        }
        let canon = std::fs::canonicalize(raw).unwrap_or_else(|_| normalize_lexical(raw));
        if !roots.iter().any(|(_, existing)| existing == &canon) {
            roots.push((raw.to_path_buf(), canon));
        }
    };
    push_root(&confinement.tree);
    for w in &confinement.writable {
        push_root(w);
    }

    confinement
        .protected
        .iter()
        .filter(|p| {
            roots.iter().any(|(raw_root, canon_root)| {
                relative_path_within_root(raw_root, canon_root, p).is_some()
            })
        })
        .cloned()
        .collect()
}

/// Wraps `(program, args)` in the active operating-system sandbox for `confinement`.
pub fn wrap_command(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
) -> Result<WrappedCommand, SandboxError> {
    let writable_protected = protected_paths_within_writable_roots(confinement);
    crate::hardlink::verify_no_hardlink_aliases(&writable_protected)?;
    verify_no_protected_symlink_escapes(confinement)?;

    let wrapped = wrap_with_caches(confinement, program, args)?;
    #[cfg(unix)]
    let wrapped = with_tools_home(confinement, wrapped)?;
    Ok(wrapped)
}

/// Puts the home of the tools in its place, for as long as `wrapped` or its process lives.
#[cfg(unix)]
fn with_tools_home(
    confinement: &Confinement,
    mut wrapped: WrappedCommand,
) -> Result<WrappedCommand, SandboxError> {
    if let Some(home) = confinement
        .tools_home
        .as_ref()
        .filter(|_| !confinement.external)
    {
        let furnished = yunta_blocking::run(|| home.furnish(&Sight::of(confinement)))?;
        wrapped
            .belongings
            .extend(furnished.map(|home| Box::new(home) as _));
    }
    Ok(wrapped)
}

/// Wraps the command with a private copy of each cache template in its environment.
fn wrap_with_caches(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
) -> Result<WrappedCommand, SandboxError> {
    #[cfg(unix)]
    if let (Some(templates), Some(scratch)) =
        (&confinement.cache_templates, &confinement.session_dir)
    {
        let mut prepared = confinement.clone();
        let (source, checkout) = match templates {
            CacheTemplates::Session(source) => (source, None),
            CacheTemplates::Command(source) => (source, Some(confinement.tree.as_path())),
        };
        let cache = crate::cache::configure(&mut prepared.env, scratch, source, checkout)?;
        if let Some(copy) = cache.as_ref().filter(|_| checkout.is_some()) {
            prepared.writable.push(copy.root.clone());
            prepared.readable.push(copy.root.clone());
        }
        let alias = cache
            .as_ref()
            .map(|copy| copy.root.as_path())
            .filter(|path| path.is_symlink());
        let mut wrapped = wrap_prepared(&prepared, program, args, alias)?;
        wrapped
            .belongings
            .extend(cache.map(|copy| Box::new(copy.owner) as _));
        return Ok(wrapped);
    }
    wrap_prepared(confinement, program, args, None)
}

fn wrap_prepared(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
    _cache_alias: Option<&Path>,
) -> Result<WrappedCommand, SandboxError> {
    if confinement.external {
        verify_declared_paths(confinement)?;
        return Ok(WrappedCommand {
            belongings: Vec::new(),
            program: program.to_path_buf(),
            options: Vec::new(),
            args: args.to_vec(),
            env: confinement.env.clone(),
            cwd: canonicalize_best_effort(&confinement.tree),
            backend: SandboxBackend::External,
            cleanup_markers: Vec::new(),
        });
    }

    #[cfg(target_os = "macos")]
    {
        crate::seatbelt::wrap_with_alias(confinement, program, args, _cache_alias)
    }

    #[cfg(target_os = "linux")]
    {
        let view = crate::probe::probe_proc_view()?;
        crate::bwrap::wrap(confinement, program, args, view)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        drop((program, args));
        Err(SandboxError::Unavailable {
            backend: "unsupported-os",
            reason: "local execution confinement requires macOS or Linux".to_string(),
            remediation: "run against a remote Unix Yunta server or declare `sandbox: external` in the machine layer".to_string(),
        })
    }
}

/// Opens a regular file for reading without following symlinks (`O_NOFOLLOW | O_NONBLOCK` on Unix),
/// returning `ErrorKind::InvalidInput` if the opened descriptor is not a regular file (such as a FIFO or directory).
pub fn open_nofollow_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits());
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path is not a regular file",
        ));
    }
    Ok(file)
}

/// Whether an entry of the configuration may open `candidate`: what [`may_be_shown`] says, and
/// never a glob.
#[must_use]
pub fn is_safe_readable_override(candidate: &Path, home: &Path, data_dir: &Path) -> bool {
    let is_glob = candidate
        .to_string_lossy()
        .contains(['?', '[', ']', '{', '}']);
    !is_glob && may_be_shown(candidate, home, data_dir)
}

/// Whether a confined process may be granted read access to `candidate`: never `/`, the home,
/// the data directory or any of their ancestors, anything inside the data directory, a built-in
/// credential directory or file, or a place with a `*` in its name, which no backend can show.
///
/// Enclosing trusted paths such as `~/.config` stay grantable because Seatbelt and bwrap
/// re-apply nested `unreadable` entries (`~/.config/gh`) last.
#[must_use]
pub fn may_be_shown(candidate: &Path, home: &Path, data_dir: &Path) -> bool {
    if has_wildcard(candidate) {
        return false;
    }
    let canon_cand = canonicalize_best_effort(candidate);
    let canon_home = canonicalize_best_effort(home);
    let canon_data = canonicalize_best_effort(data_dir);
    if canon_cand == Path::new("/")
        || canon_home.starts_with(&canon_cand)
        || canon_data.starts_with(&canon_cand)
        || canon_cand.starts_with(&canon_data)
    {
        return false;
    }
    !yunta_domain::config::KNOWN_CREDENTIAL_DIRS
        .iter()
        .chain(yunta_domain::config::KNOWN_CREDENTIAL_FILES)
        .any(|cred| canon_cand.starts_with(canonicalize_best_effort(&canon_home.join(cred))))
}

/// Whether a `permissions.read.deny` entry hides `candidate`: the entry names it or an ancestor,
/// or, for an entry whose last component holds `*`, an ancestor's name in the entry's directory
/// matches that component. Every entry counts: configuration parsing refuses an entry the
/// sandbox would not enforce as written, so there is nothing to skip here.
#[must_use]
pub fn matches_read_deny(candidate: &Path, read_deny: &[String], host_paths: &HostPaths) -> bool {
    read_deny.iter().any(|raw_deny| {
        let expanded = host_paths.expand_tilde(raw_deny);
        let leaf_pattern = expanded
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|leaf| leaf.contains('*'));
        match (expanded.parent(), leaf_pattern) {
            (Some(deny_parent), Some(leaf_pattern)) => {
                let canon_deny_parent = canonicalize_best_effort(deny_parent);
                candidate.ancestors().any(|ancestor| {
                    match (
                        ancestor.parent(),
                        ancestor.file_name().and_then(|n| n.to_str()),
                    ) {
                        (Some(parent), Some(name)) => {
                            (parent == canon_deny_parent || parent == deny_parent)
                                && leaf_glob_matches(leaf_pattern, name)
                        }
                        _ => false,
                    }
                })
            }
            _ => {
                candidate.starts_with(canonicalize_best_effort(&expanded))
                    || candidate.starts_with(&expanded)
            }
        }
    })
}

/// Whether `name` matches a leaf glob in which `*` stands for any run of characters and every
/// other character for itself: the one pattern language of `permissions.read.deny` and of a
/// replaceable file's temporaries, which Seatbelt renders as a regular expression and `bwrap`
/// expands against the directory. Seatbelt takes no account of letter case, like the disk of a Mac.
pub(crate) fn leaf_glob_matches(pattern: &str, name: &str) -> bool {
    let letters = |text: &str| -> Vec<char> {
        if cfg!(target_os = "macos") {
            text.to_lowercase().chars().collect()
        } else {
            text.chars().collect()
        }
    };
    let (p, t) = (letters(pattern), letters(name));
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while ti < t.len() {
        if p.get(pi) == Some(&'*') {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if pi < p.len() && p.get(pi) == t.get(ti) {
            pi += 1;
            ti += 1;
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_leaf_glob_read_deny_hides_every_descendant_of_a_matching_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let host_paths = HostPaths {
            home: canonicalize_best_effort(tmp.path()),
            path_var: String::new(),
            system_root: tmp.path().join("system-root"),
            administrator_uid: 0,
        };
        let nested_bin = host_paths
            .home
            .join(".codex/packages/standalone/current/bin/codex");
        assert!(matches_read_deny(
            &nested_bin,
            &["~/.codex/*".into()],
            &host_paths
        ));
        assert!(!matches_read_deny(
            &host_paths.home.join(".local/bin/codex"),
            &["~/.codex/*".into()],
            &host_paths
        ));
    }

    #[test]
    fn a_folder_with_a_star_in_its_name_may_not_be_shown() {
        let may = |folder| may_be_shown(folder, Path::new("/home/ana"), Path::new("/srv/yunta"));
        assert!(may(Path::new("/home/ana/[shop] {a}?/.git")));
        assert!(!may(Path::new("/home/ana/shop*/.git")));
    }

    #[test]
    fn normalize_lexical_preserves_leading_parent_dir_on_relative_paths() {
        assert_eq!(
            normalize_lexical(Path::new("../foo")),
            PathBuf::from("../foo")
        );
        assert_eq!(
            normalize_lexical(Path::new("a/b/../c")),
            PathBuf::from("a/c")
        );
        assert_eq!(
            normalize_lexical(Path::new("/a/../../etc/passwd")),
            PathBuf::from("/etc/passwd")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_leads_to_one_place_however_its_path_is_written() {
        let td = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(td.path()).unwrap();
        let (file, link) = (root.join("file"), root.join("link"));
        std::fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        // Longer than any path a system takes.
        let long = root.join("./".repeat(4096)).join("link");
        for written in [link.clone(), link.join(""), link.join("."), long] {
            assert_eq!(canonicalize_best_effort(&written), file);
        }
    }

    #[cfg(unix)]
    #[test]
    fn wrap_command_scopes_hardlink_check_to_writable_roots_only() {
        let td = tempfile::tempdir().unwrap();
        let tree = td.path().join("tree");
        let external_ro = td.path().join("home/.agents/skills");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&external_ro).unwrap();

        // A hardlinked file inside a non-writable external protected directory (`~/.agents/skills`)
        // must NOT trigger HardlinkAlias because writes outside `tree`/`writable` are globally denied.
        let ext_file = external_ro.join("skill.md");
        let ext_link = external_ro.join("skill-hardlink.md");
        std::fs::write(&ext_file, "# skill\n").unwrap();
        std::fs::hard_link(&ext_file, &ext_link).unwrap();

        let conf_ok = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: vec![external_ro.clone()],
            unreadable: Vec::new(),
            readable: Vec::new(),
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
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
            external: true,
            helper_binary: None,
        };
        assert!(
            wrap_command(&conf_ok, Path::new("/bin/true"), &[]).is_ok(),
            "hardlinked protected path outside tree/writable must not fail wrap_command"
        );

        // A hardlinked protected file INSIDE `tree` must still be rejected.
        let inner_file = tree.join("protected.txt");
        let inner_link = tree.join("alias.txt");
        std::fs::write(&inner_file, "secret").unwrap();
        std::fs::hard_link(&inner_file, &inner_link).unwrap();
        let conf_bad = Confinement {
            protected: vec![inner_file],
            ..conf_ok
        };
        let err = wrap_command(&conf_bad, Path::new("/bin/true"), &[]).unwrap_err();
        assert!(
            matches!(err, SandboxError::HardlinkAlias { .. }),
            "expected HardlinkAlias for protected file inside writable tree, got: {err:?}"
        );
    }

    #[test]
    fn wrap_refuses_wildcards_in_writable_or_readable_and_temporaries_outside_the_target_directory()
    {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let target = home.join(".codex/auth.json");
        let base = Confinement {
            tree: td.path().to_path_buf(),
            writable: Vec::new(),
            replaceable: Vec::new(),
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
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
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
            external: true,
            helper_binary: None,
        };
        let wrap = |conf: &Confinement| wrap_command(conf, Path::new("/bin/true"), &[]);

        let wildcard_writable = Confinement {
            writable: vec![home.join(".claude.json.tmp.*")],
            ..base.clone()
        };
        assert!(matches!(
            wrap(&wildcard_writable),
            Err(SandboxError::WildcardPath {
                list: "writable",
                ..
            })
        ));
        let wildcard_readable = Confinement {
            readable: vec![home.join(".cargo/*")],
            ..base.clone()
        };
        assert!(matches!(
            wrap(&wildcard_readable),
            Err(SandboxError::WildcardPath {
                list: "readable",
                ..
            })
        ));

        let opens_a_folder = Confinement {
            system: vec![SystemPart::Path(td.path().to_path_buf())],
            ..base.clone()
        };
        assert!(matches!(
            wrap(&opens_a_folder),
            Err(SandboxError::NotOfTheSystem { .. })
        ));

        for temporary in [
            home.join(".auth-*"),
            home.join(".codex/sub/.auth-*"),
            home.join(".codex/.auth-tmp"),
        ] {
            let misplaced = Confinement {
                replaceable: vec![ReplaceableFile {
                    target: target.clone(),
                    temporary: temporary.clone(),
                }],
                ..base.clone()
            };
            assert!(
                matches!(
                    wrap(&misplaced),
                    Err(SandboxError::ReplaceableTemporaryNotSibling { .. })
                ),
                "`{}` must be refused as the temporary of `{}`",
                temporary.display(),
                target.display()
            );
        }

        let sibling = Confinement {
            replaceable: vec![ReplaceableFile {
                target: target.clone(),
                temporary: home.join(".codex/.auth-*"),
            }],
            ..base
        };
        assert!(wrap(&sibling).is_ok());
    }

    pub(crate) fn writable_box(tree: &Path, writable: Vec<PathBuf>) -> Confinement {
        Confinement {
            tree: tree.to_path_buf(),
            writable,
            replaceable: Vec::new(),
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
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
        }
    }

    #[cfg(unix)]
    type Wrap = fn(&Confinement) -> Result<WrappedCommand, SandboxError>;

    /// Each backend's wrap, so a rule both backends hold is checked on both.
    #[cfg(unix)]
    fn both_backends() -> [(&'static str, Wrap); 2] {
        [
            ("seatbelt", |conf| {
                crate::seatbelt::wrap(conf, Path::new("/bin/sh"), &[])
            }),
            ("bubblewrap", |conf| {
                crate::bwrap::wrap_with_bin(
                    conf,
                    Path::new("/bin/sh"),
                    &[],
                    crate::bwrap::ProcView::Own,
                    PathBuf::from("/usr/bin/bwrap"),
                )
            }),
        ]
    }

    /// A writable entry inside another writable entry that is a symbolic link refuses the box on
    /// both backends, naming the entry, while a plain nested directory passes the rule.
    #[cfg(unix)]
    #[test]
    fn a_nested_writable_entry_that_is_a_link_refuses_the_box_on_both_backends() {
        let td = tempfile::tempdir().unwrap();
        let root = canonicalize_best_effort(td.path()).join("work");
        let elsewhere = canonicalize_best_effort(td.path()).join("elsewhere");
        let nested_dir = root.join("dir");
        let nested_link = root.join("link");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &nested_link).unwrap();

        let linked = writable_box(&root, vec![root.clone(), nested_link.clone()]);
        let plain = writable_box(&root, vec![root.clone(), nested_dir]);
        for (backend, wrap) in both_backends() {
            match wrap(&linked) {
                Err(SandboxError::NestedWritableLink { path }) => {
                    assert_eq!(path, nested_link, "{backend} names the entry");
                }
                other => panic!("{backend} must refuse the nested link, got {other:?}"),
            }
            assert!(
                !matches!(wrap(&plain), Err(SandboxError::NestedWritableLink { .. })),
                "{backend} must not refuse a plain nested directory"
            );
        }
        assert!(verify_no_nested_writable_link(&plain.writable).is_ok());
    }

    /// A process confined at one launch can replace a directory between two writable entries
    /// with a link, so a link at any component of a nested entry's path below the outer entry
    /// refuses the box on both backends, naming the entry. A link above the outer entry, as `/var`
    /// is on macOS, still resolves, whichever spelling each entry uses, and an entry below plain
    /// directories passes.
    #[cfg(unix)]
    #[test]
    fn a_link_anywhere_below_the_outer_writable_entry_refuses_the_nested_entry() {
        let td = tempfile::tempdir().unwrap();
        let base = canonicalize_best_effort(td.path());
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("leaf")).unwrap();
        let real = base.join("real");
        std::fs::create_dir_all(real.join("work/plain/leaf")).unwrap();
        std::os::unix::fs::symlink(&real, base.join("host")).unwrap();
        // `host` is a host ancestor that is a link: `host/work` is `real/work`.
        let root = base.join("host/work");
        std::os::unix::fs::symlink(&elsewhere, root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("link")).unwrap();

        for outer in [root.clone(), real.join("work")] {
            for (backend, wrap) in both_backends() {
                for linked in [root.join("sub/leaf"), root.join("link"), root.join("sub")] {
                    match wrap(&writable_box(&root, vec![outer.clone(), linked.clone()])) {
                        Err(SandboxError::NestedWritableLink { path }) => {
                            assert_eq!(path, linked, "{backend} names the entry");
                        }
                        other => panic!(
                            "{backend} must refuse `{}` inside `{}`, got {other:?}",
                            linked.display(),
                            outer.display()
                        ),
                    }
                }
                let plain = writable_box(&root, vec![outer.clone(), root.join("plain/leaf")]);
                assert!(
                    !matches!(wrap(&plain), Err(SandboxError::NestedWritableLink { .. })),
                    "{backend} must not refuse an entry below plain directories"
                );
            }
        }
    }

    /// A backend grants an entry by what it resolves to, so the rule resolves it the same way,
    /// one component at a time, and judges each link where it stands. Each spelling that reaches
    /// a link inside a writable entry refuses the box on both backends: `..` after the link,
    /// which leaves the directory the link leads to; an alias outside every writable entry whose
    /// target passes through the link; and, past a component that does not exist, the cleaned
    /// spelling the backend is given. An alias whose target passes through no such link, `..`
    /// between plain directories, and an entry whose cleaned spelling alone names such a link,
    /// which no backend is given, pass.
    #[cfg(unix)]
    #[test]
    fn a_link_inside_a_writable_entry_refuses_whatever_spelling_reaches_it() {
        let td = tempfile::tempdir().unwrap();
        let base = canonicalize_best_effort(td.path());
        let root = base.join("work");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(root.join("plain/leaf")).unwrap();
        std::fs::create_dir_all(elsewhere.join("inner/leaf")).unwrap();
        // `work/link` is what a process confined to `work` could have planted.
        std::os::unix::fs::symlink(elsewhere.join("inner"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("link/leaf"), base.join("through-link")).unwrap();
        std::os::unix::fs::symlink(root.join("plain"), base.join("to-plain")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("inner"), base.join("alias")).unwrap();
        std::fs::create_dir_all(elsewhere.join("work/link")).unwrap();

        let mut refused = vec![
            // `work/link/..` is `elsewhere`, where the link leads, and not `work`.
            root.join("link/../inner/leaf"),
            base.join("through-link"),
            // Nothing resolves past `absent`, so the grant is the cleaned `work/link/leaf`.
            root.join("absent/../link/leaf"),
        ];
        // A volume that ignores case reaches the same link under another spelling of `work`.
        let other_case = base.join("WORK");
        if other_case.exists() {
            refused.push(other_case.join("link/leaf"));
        }
        let passing = [
            base.join("to-plain/leaf"),
            root.join("plain/../plain/leaf"),
            // `alias/..` is `elsewhere`, so this is the plain `elsewhere/work/link`; cleaned, it
            // would read `work/link`.
            base.join("alias/../work/link"),
        ];
        for (backend, wrap) in both_backends() {
            for entry in &refused {
                match wrap(&writable_box(&root, vec![root.clone(), entry.clone()])) {
                    Err(SandboxError::NestedWritableLink { path }) => {
                        assert_eq!(&path, entry, "{backend} names the entry");
                    }
                    other => panic!("{backend} must refuse `{}`, got {other:?}", entry.display()),
                }
            }
            for entry in &passing {
                let plain = writable_box(&root, vec![root.clone(), entry.clone()]);
                assert!(
                    !matches!(wrap(&plain), Err(SandboxError::NestedWritableLink { .. })),
                    "{backend} must not refuse `{}`",
                    entry.display()
                );
            }
        }
    }

    /// Makes `base/first-1` lead to `mid` and `mid/second-1` lead to `end`, each through a chain
    /// of links that resolves alone, on Linux and on macOS, while a path through both takes more
    /// links than one lookup follows.
    #[cfg(unix)]
    fn two_link_chains(base: &Path, mid: &Path, end: &Path) {
        let chain = |dir: &Path, name: &str, links: usize, end: &Path| {
            for at in 1..=links {
                let target = if at == links {
                    end.to_path_buf()
                } else {
                    dir.join(format!("{name}-{}", at + 1))
                };
                std::os::unix::fs::symlink(target, dir.join(format!("{name}-{at}"))).unwrap();
            }
        };
        let (first, second) = (30, 11);
        assert!(first + second > MAX_LINKS_FOLLOWED);
        chain(base, "first", first, mid);
        chain(mid, "second", second, end);
    }

    /// The path a backend is given is resolved too. An entry that takes more links than one
    /// lookup follows does not resolve, so the backend is given a resolved ancestor plus the
    /// rest, which resolves afresh: a link inside a writable entry on that path refuses the box,
    /// though the walk of the entry as written gives up before it.
    #[cfg(unix)]
    #[test]
    fn a_link_on_the_path_a_backend_is_given_refuses_the_box() {
        let td = tempfile::tempdir().unwrap();
        let base = canonicalize_best_effort(td.path());
        let root = base.join("work");
        let mid = base.join("mid");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&mid).unwrap();
        std::fs::create_dir_all(base.join("elsewhere/leaf")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("link")).unwrap();
        two_link_chains(&base, &mid, &root);

        let entry = base.join("first-1/second-1/link/leaf");
        assert_eq!(
            canonicalize_best_effort(&entry),
            mid.join("second-1/link/leaf"),
            "the backend is given the resolved ancestor plus the rest"
        );
        for (backend, wrap) in both_backends() {
            match wrap(&writable_box(&root, vec![root.clone(), entry.clone()])) {
                Err(SandboxError::NestedWritableLink { path }) => {
                    assert_eq!(path, entry, "{backend} names the entry");
                }
                other => panic!("{backend} must refuse `{}`, got {other:?}", entry.display()),
            }
        }
    }

    /// A writable entry is the directory its grant leads to. A root that takes more links than
    /// one lookup follows is granted as a resolved ancestor plus the rest, which names the
    /// directory under another spelling: a link inside that directory refuses the box as one
    /// inside a root spelled plainly does, and a plain directory inside it passes.
    #[cfg(unix)]
    #[test]
    fn a_link_inside_the_directory_a_grant_leads_to_refuses_the_box() {
        let td = tempfile::tempdir().unwrap();
        let base = canonicalize_best_effort(td.path());
        let work = base.join("work");
        let mid = base.join("mid");
        std::fs::create_dir_all(work.join("plain")).unwrap();
        std::fs::create_dir_all(&mid).unwrap();
        std::fs::create_dir_all(base.join("elsewhere/leaf")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), work.join("link")).unwrap();
        two_link_chains(&base, &mid, &work);

        let root = base.join("first-1/second-1");
        assert_eq!(
            canonicalize_best_effort(&root),
            mid.join("second-1"),
            "the backend is given the resolved ancestor plus the rest"
        );
        let entry = work.join("link/leaf");
        for (backend, wrap) in both_backends() {
            match wrap(&writable_box(&work, vec![root.clone(), entry.clone()])) {
                Err(SandboxError::NestedWritableLink { path }) => {
                    assert_eq!(path, entry, "{backend} names the entry");
                }
                other => panic!("{backend} must refuse `{}`, got {other:?}", entry.display()),
            }
            let plain = writable_box(&work, vec![root.clone(), work.join("plain")]);
            assert!(
                !matches!(wrap(&plain), Err(SandboxError::NestedWritableLink { .. })),
                "{backend} must not refuse a plain directory inside the root"
            );
        }
    }

    /// A directory a session may write is that directory under every name it has. On macOS the
    /// data volume gives each directory a second name with no link in it, and a link inside a
    /// writable entry, at its top or deeper, refuses the box when the entry reaches it by that
    /// name, while a plain directory reached by it passes.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_link_inside_a_writable_entry_refuses_under_another_name_of_the_directory() {
        let td = tempfile::tempdir().unwrap();
        let base = canonicalize_best_effort(td.path());
        let root = base.join("work");
        std::fs::create_dir_all(root.join("plain/leaf")).unwrap();
        std::fs::create_dir_all(base.join("elsewhere/leaf")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("plain/link")).unwrap();
        let other_name = Path::new("/System/Volumes/Data").join(root.strip_prefix("/").unwrap());
        assert!(
            other_name.join("plain/leaf").is_dir(),
            "the data volume names the root too"
        );

        for (backend, wrap) in both_backends() {
            for entry in [
                other_name.join("link/leaf"),
                other_name.join("plain/link/leaf"),
            ] {
                match wrap(&writable_box(&root, vec![root.clone(), entry.clone()])) {
                    Err(SandboxError::NestedWritableLink { path }) => {
                        assert_eq!(path, entry, "{backend} names the entry");
                    }
                    other => panic!("{backend} must refuse `{}`, got {other:?}", entry.display()),
                }
            }
            let plain = writable_box(&root, vec![root.clone(), other_name.join("plain/leaf")]);
            assert!(
                !matches!(wrap(&plain), Err(SandboxError::NestedWritableLink { .. })),
                "{backend} must not refuse a plain directory under the other name"
            );
        }
    }

    /// A relative entry is judged from the directory it resolves in, so a first component that
    /// is a link inside a writable entry refuses it as an absolute spelling of it would.
    #[cfg(unix)]
    #[test]
    fn a_relative_writable_entry_is_judged_from_the_directory_it_resolves_in() {
        let td = tempfile::tempdir().unwrap();
        let base = canonicalize_best_effort(td.path());
        let root = base.join("work");
        std::fs::create_dir_all(root.join("plain/leaf")).unwrap();
        std::fs::create_dir_all(base.join("elsewhere/leaf")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("link")).unwrap();

        let linked = PathBuf::from("link/leaf");
        match verify_no_nested_writable_link_from(&[root.clone(), linked.clone()], &root) {
            Err(SandboxError::NestedWritableLink { path }) => assert_eq!(path, linked),
            other => panic!("a relative entry through the link must be refused, got {other:?}"),
        }
        let plain = [root.clone(), PathBuf::from("plain/leaf")];
        assert!(verify_no_nested_writable_link_from(&plain, &root).is_ok());
    }

    /// A box's `Debug` names each environment variable and prints none of their values.
    #[test]
    fn a_box_prints_its_environment_keys_and_no_value() {
        let mut conf = writable_box(Path::new("/tmp/tree"), Vec::new());
        conf.env.insert(
            "ANTHROPIC_API_KEY".to_string(),
            "sk-secret-value".to_string(),
        );
        conf.env.insert(
            "YUNTA_GATEWAY_HEADER".to_string(),
            "run-token-value".to_string(),
        );
        let printed = format!("{conf:?}");
        assert!(printed.contains("ANTHROPIC_API_KEY"), "{printed}");
        assert!(printed.contains("YUNTA_GATEWAY_HEADER"), "{printed}");
        assert!(!printed.contains("sk-secret-value"), "{printed}");
        assert!(!printed.contains("run-token-value"), "{printed}");
    }

    /// A wrapped command's `Debug` names each environment variable and prints neither a value nor
    /// an option, since the Linux sandbox receives the values as options.
    #[test]
    fn a_wrapped_command_prints_its_environment_keys_and_no_value() {
        let wrapped = WrappedCommand {
            belongings: Vec::new(),
            program: PathBuf::from("/usr/bin/bwrap"),
            options: vec![
                "--setenv".to_string(),
                "ANTHROPIC_API_KEY".to_string(),
                "sk-secret-value".to_string(),
            ],
            args: Vec::new(),
            env: BTreeMap::from([(
                "ANTHROPIC_API_KEY".to_string(),
                "sk-secret-value".to_string(),
            )]),
            cwd: PathBuf::from("/tmp/tree"),
            backend: SandboxBackend::External,
            cleanup_markers: Vec::new(),
        };
        let printed = format!("{wrapped:?}");
        assert!(printed.contains("ANTHROPIC_API_KEY"), "{printed}");
        assert!(printed.contains("/usr/bin/bwrap"), "{printed}");
        assert!(!printed.contains("sk-secret-value"), "{printed}");
    }

    /// Neither kind of proxy endpoint prints its token, alone or inside the box that holds it,
    /// and each still prints where the proxy listens.
    #[test]
    fn a_proxy_endpoint_never_prints_its_token() {
        let endpoints = [
            (
                ProxyEndpoint::LoopbackTcp {
                    port: 41234,
                    token: "proxy-token-value".to_string(),
                },
                "41234",
            ),
            (
                ProxyEndpoint::UnixSocket {
                    socket_path: PathBuf::from("/run/yunta/proxy.sock"),
                    token: "proxy-token-value".to_string(),
                },
                "/run/yunta/proxy.sock",
            ),
        ];
        for (endpoint, listens_at) in endpoints {
            let mut conf = writable_box(Path::new("/tmp/tree"), Vec::new());
            conf.network = Network::Proxy(endpoint.clone());
            for printed in [format!("{endpoint:?}"), format!("{conf:?}")] {
                assert!(printed.contains(listens_at), "{printed}");
                assert!(!printed.contains("proxy-token-value"), "{printed}");
            }
        }
    }
}
