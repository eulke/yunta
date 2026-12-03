//! In-memory write and command authorization for live agent sessions.
//!
//! Drivers call [`PolicyBroker`] directly before or around tool execution
//! instead of spawning a subprocess hook over loopback HTTP. The engine owns the
//! concrete implementation backed by [`Fence`](crate::fence::Fence),
//! [`Confinement`](crate::confinement::Confinement), and the run log; tests
//! without policy enforcement pass [`AllowAllPolicyBroker`].

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::confinement::Confinement;
use crate::fence::lexical_absolute;
use crate::SessionId;

/// What a [`PolicyBroker`] decides when a session asks to write paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteDecision {
    Allow,
    Deny { reason: String },
}

/// What a [`PolicyBroker`] decides when a session asks to run a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandDecision {
    Allow,
    Deny { reason: String },
}

/// In-memory policy callback invoked by drivers during a live session.
#[async_trait]
pub trait PolicyBroker: Send + Sync {
    /// Judges whether `session` may write every path in `paths`.
    async fn authorize_write(&self, session: &SessionId, paths: &[PathBuf]) -> WriteDecision;

    /// Judges whether `session` may run `command` with `args` in `cwd`.
    async fn authorize_command(
        &self,
        session: &SessionId,
        command: &str,
        args: &[String],
        cwd: &Path,
    ) -> CommandDecision;

    /// Records that `session` wrote `paths`, so between-turn formatters see them.
    async fn on_file_written(&self, session: &SessionId, paths: &[PathBuf]);
}

/// A permissive [`PolicyBroker`] for adapter unit tests and harnesses that do
/// not test fence or command enforcement.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAllPolicyBroker;

#[async_trait]
impl PolicyBroker for AllowAllPolicyBroker {
    async fn authorize_write(&self, _session: &SessionId, _paths: &[PathBuf]) -> WriteDecision {
        WriteDecision::Allow
    }

    async fn authorize_command(
        &self,
        _session: &SessionId,
        _command: &str,
        _args: &[String],
        _cwd: &Path,
    ) -> CommandDecision {
        CommandDecision::Allow
    }

    async fn on_file_written(&self, _session: &SessionId, _paths: &[PathBuf]) {}
}

/// Returns `true` when `path` exists on disk as a symbolic link.
pub fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Canonicalizes the deepest existing ancestor of `abs` and reattaches any
/// non-existent trailing path components.
pub fn resolve_canonical_with_suffix(abs: &Path) -> std::io::Result<PathBuf> {
    let mut cur = abs;
    let mut suffix: Vec<OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => {
                let mut canonical = std::fs::canonicalize(cur)?;
                for part in suffix.iter().rev() {
                    canonical.push(part);
                }
                return Ok(canonical);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(err);
                };
                suffix.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(err);
                };
                cur = parent;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Returns a copy of `confinement` whose writable roots and git register are
/// resolved via [`resolve_canonical_with_suffix`] so comparisons against
/// canonicalized targets match across OS directory symlinks (such as `/var` ->
/// `/private/var` on macOS).
pub fn canonicalize_confinement(confinement: &Confinement) -> Confinement {
    let mut canonical = confinement.clone();
    canonical.roots = confinement
        .roots
        .iter()
        .map(|root| resolve_canonical_with_suffix(root).unwrap_or_else(|_| root.clone()))
        .collect();
    canonical.git_register = confinement
        .git_register
        .as_ref()
        .map(|reg| resolve_canonical_with_suffix(reg).unwrap_or_else(|_| reg.clone()));
    canonical
}

/// Result of resolving a candidate path against on-disk symlinks and canonical ancestors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    /// Lexical absolute path resolved against `cwd`.
    pub lexical: PathBuf,
    /// Component-by-component canonicalized path with any non-existent suffix reattached.
    pub canonical: PathBuf,
    /// Canonicalized `cwd` (or deepest existing ancestor + suffix).
    pub canonical_cwd: PathBuf,
    /// Whether the target path itself exists on disk as a symlink.
    pub target_is_symlink: bool,
    /// Whether a symlink inside `cwd` precedes a `..` component in the path.
    pub symlink_before_parent_dir: bool,
}

struct WalkState {
    cur: PathBuf,
    tail: Vec<OsString>,
    crossed_cwd_symlink: bool,
    target_is_symlink: bool,
    symlink_before_parent_dir: bool,
}

impl WalkState {
    fn new() -> Self {
        Self {
            cur: PathBuf::new(),
            tail: Vec::new(),
            crossed_cwd_symlink: false,
            target_is_symlink: false,
            symlink_before_parent_dir: false,
        }
    }

    fn step(
        &mut self,
        component: std::path::Component<'_>,
        canonical_cwd: &Path,
    ) -> std::io::Result<()> {
        use std::path::Component;
        match component {
            Component::Prefix(p) => self.cur.push(p.as_os_str()),
            Component::RootDir => self.cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                self.target_is_symlink = false;
                if self.crossed_cwd_symlink {
                    self.symlink_before_parent_dir = true;
                }
                if self.tail.pop().is_none() {
                    self.cur.pop();
                }
            }
            Component::Normal(seg) => self.step_normal(seg, canonical_cwd)?,
        }
        Ok(())
    }

    fn step_normal(&mut self, seg: &std::ffi::OsStr, canonical_cwd: &Path) -> std::io::Result<()> {
        self.target_is_symlink = false;
        if !self.tail.is_empty() {
            self.tail.push(seg.to_os_string());
            return Ok(());
        }
        let parent_in_cwd = self.cur.starts_with(canonical_cwd);
        self.cur.push(seg);
        match std::fs::symlink_metadata(&self.cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                self.target_is_symlink = true;
                if parent_in_cwd {
                    self.crossed_cwd_symlink = true;
                }
                self.cur = std::fs::canonicalize(&self.cur)?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {
                self.cur.pop();
                self.tail.push(seg.to_os_string());
            }
            Err(err) => return Err(err),
        }
        Ok(())
    }

    fn into_canonical(mut self) -> std::io::Result<PathBuf> {
        if !self.cur.as_os_str().is_empty() {
            self.cur = std::fs::canonicalize(&self.cur)?;
        }
        for part in self.tail {
            self.cur.push(part);
        }
        Ok(self.cur)
    }
}

impl ResolvedTarget {
    /// Resolves `raw` relative to `cwd` component-by-component against on-disk
    /// symlinks and canonical ancestors.
    pub fn resolve(cwd: &Path, raw: &Path) -> std::io::Result<Self> {
        let lexical = lexical_absolute(cwd, raw);
        let canonical_cwd = resolve_canonical_with_suffix(cwd)?;
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else if cwd.is_absolute() {
            cwd.join(raw)
        } else {
            canonical_cwd.join(raw)
        };
        let mut state = WalkState::new();
        for component in joined.components() {
            state.step(component, &canonical_cwd)?;
        }
        let target_is_symlink = state.target_is_symlink;
        let symlink_before_parent_dir = state.symlink_before_parent_dir;
        let canonical = state.into_canonical()?;
        Ok(Self {
            lexical,
            canonical,
            canonical_cwd,
            target_is_symlink,
            symlink_before_parent_dir,
        })
    }

    /// True when the lexical path sits inside `cwd` while its canonical target
    /// resolves outside `canonical_cwd`.
    pub fn escaped_cwd(&self, cwd: &Path) -> bool {
        let lexical_cwd = lexical_absolute(cwd, Path::new("."));
        (self.lexical.starts_with(&lexical_cwd) || self.lexical.starts_with(&self.canonical_cwd))
            && !self.canonical.starts_with(&self.canonical_cwd)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn resolve_follows_symlink_before_parent_dir() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("repo");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.join("sub"), cwd.join("src/escape")).unwrap();

        let resolved = ResolvedTarget::resolve(&cwd, Path::new("src/escape/../pwned.txt")).unwrap();
        let canonical_outside = std::fs::canonicalize(&outside).unwrap();
        assert_eq!(resolved.canonical, canonical_outside.join("pwned.txt"));
        assert!(resolved.symlink_before_parent_dir);
        assert!(resolved.escaped_cwd(&cwd));
        assert!(!resolved.target_is_symlink);
    }

    #[test]
    fn resolve_rejects_dangling_symlink_before_parent_dir() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("repo");
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::os::unix::fs::symlink(root.path().join("missing/sub"), cwd.join("src/dangling"))
            .unwrap();

        let err =
            ResolvedTarget::resolve(&cwd, Path::new("src/dangling/../pwned.txt")).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn resolve_allows_canonical_target_under_symlinked_cwd_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let real_parent = root.path().join("private_parent");
        let link_parent = root.path().join("var_parent");
        let real_repo = real_parent.join("repo");
        std::fs::create_dir_all(real_repo.join("src")).unwrap();
        std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();

        let non_canonical_cwd = link_parent.join("repo");
        let canonical_target = std::fs::canonicalize(&real_repo)
            .unwrap()
            .join("src/ok.txt");
        let resolved = ResolvedTarget::resolve(&non_canonical_cwd, &canonical_target).unwrap();
        assert_eq!(resolved.canonical, canonical_target);
        assert!(!resolved.target_is_symlink);
        assert!(!resolved.symlink_before_parent_dir);
        assert!(!resolved.escaped_cwd(&non_canonical_cwd));

        let with_dotdot =
            ResolvedTarget::resolve(&non_canonical_cwd, Path::new("src/../src/ok.txt")).unwrap();
        assert_eq!(with_dotdot.canonical, canonical_target);
        assert!(!with_dotdot.symlink_before_parent_dir);
        assert!(!with_dotdot.escaped_cwd(&non_canonical_cwd));
    }
}
