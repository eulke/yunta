//! In-process session write and command policy enforcement.
//!
//! [`EnginePolicyBroker`] replaces out-of-band CLI hooks: every write check
//! runs against the session's live [`Fence`] and [`Confinement`], logs
//! [`WriteRefusedPayload`] to the run log before returning [`WriteDecision`],
//! checks command permissions against [`PermissionsConfig`], and collects
//! paths written through driver file operations for between-turn formatting.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use yunta_core::events::{
    EventPayload, SessionEvent, StoredEvent, ToolTarget, WriteRefusedPayload,
};
use yunta_core::fence::{format_refusals, lexical_absolute, Fence, Refusal, Verdict};
use yunta_core::port::policy_broker::{
    canonicalize_confinement, resolve_canonical_with_suffix, ResolvedTarget,
};
use yunta_core::port::{CommandDecision, PolicyBroker, WriteDecision};
use yunta_core::{Confinement, NodeId, PermissionsConfig, SessionId, ToolNaming, Unredactable};
use yunta_storage::StorageError;

use super::host::RunToolsHost;
use super::listener::RunToolsSession;
use super::session::RunToolError;
use crate::run_log::RunLog;

/// Per-session in-memory [`PolicyBroker`] enforcing write scope fences,
/// command permissions, refusal audit logging, and written-path tracking.
pub struct EnginePolicyBroker {
    fence: RwLock<Fence>,
    confinement: Confinement,
    permissions: Option<PermissionsConfig>,
    cwd: PathBuf,
    canonical_cwd: PathBuf,
    naming: ToolNaming,
    node: NodeId,
    host: Option<Arc<RunToolsHost>>,
    written: Mutex<Vec<PathBuf>>,
    /// The most recent refusal whose log append failed. The engine answered it
    /// all the same; the attempt or turn loop reads it and fails with the
    /// storage cause.
    unrecorded: Mutex<Option<RunToolError>>,
}

impl EnginePolicyBroker {
    /// Creates a policy broker bound to one session attempt.
    pub fn new(
        fence: Fence,
        confinement: Confinement,
        permissions: Option<PermissionsConfig>,
        cwd: PathBuf,
        naming: ToolNaming,
        node: NodeId,
        host: Option<Arc<RunToolsHost>>,
    ) -> Self {
        let canonical_cwd = resolve_canonical_with_suffix(&cwd).unwrap_or_else(|_| cwd.clone());
        Self {
            fence: RwLock::new(fence),
            confinement,
            permissions,
            cwd,
            canonical_cwd,
            naming,
            node,
            host,
            written: Mutex::new(Vec::new()),
            unrecorded: Mutex::new(None),
        }
    }

    /// Replaces the active fence in place after an engine scope grant on a
    /// live session so subsequent write checks immediately see the widened
    /// scope.
    pub fn set_fence(&self, fence: Fence) {
        *self.fence.write().unwrap_or_else(|e| e.into_inner()) = fence;
    }

    /// Returns and clears paths recorded via [`PolicyBroker::on_file_written`]
    /// since the last drain.
    pub fn take_written_paths(&self) -> Vec<PathBuf> {
        let mut written = self.written.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *written)
    }

    /// Takes the refusal whose log append failed, if one was recorded.
    pub(crate) fn take_unrecorded(&self) -> Option<RunToolError> {
        self.unrecorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Records `error` as a refusal whose log append failed.
    pub(crate) fn left_unrecorded(&self, error: RunToolError) {
        *self.unrecorded.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
    }

    fn judge_write_path(
        &self,
        fence: &Fence,
        canonical_confinement: &Confinement,
        path: &Path,
    ) -> Option<(Refusal, PathBuf)> {
        let lexical = lexical_absolute(&self.cwd, path);
        let Ok(resolved) = ResolvedTarget::resolve(&self.cwd, path) else {
            return Some((
                fence.refusal_for(&self.cwd, lexical, &self.confinement, None),
                self.cwd.clone(),
            ));
        };
        if resolved.target_is_symlink {
            return Some((
                fence.refusal_for(&self.cwd, resolved.lexical, &self.confinement, None),
                self.cwd.clone(),
            ));
        }
        if resolved.symlink_before_parent_dir || resolved.escaped_cwd(&self.cwd) {
            return Some((
                fence.refusal_for(
                    &resolved.canonical_cwd,
                    resolved.canonical,
                    canonical_confinement,
                    None,
                ),
                resolved.canonical_cwd,
            ));
        }
        if let Verdict::Refused(refusal) = fence.judge(
            &resolved.canonical_cwd,
            &resolved.canonical,
            canonical_confinement,
        ) {
            return Some((refusal, resolved.canonical_cwd));
        }
        let lexical_cwd = lexical_absolute(&self.cwd, Path::new("."));
        if !path.is_absolute() || resolved.lexical.starts_with(&lexical_cwd) {
            if let Verdict::Refused(refusal) =
                fence.judge(&lexical_cwd, &resolved.lexical, &self.confinement)
            {
                return Some((refusal, lexical_cwd));
            }
        }
        None
    }

    async fn record_write_refusal(&self, session: &SessionId, target: ToolTarget) {
        let payload = EventPayload::Session(SessionEvent::WriteRefused(WriteRefusedPayload::new(
            session.clone(),
            target,
        )));
        if let Some(host) = &self.host {
            let log = RunLog::new(
                &host.storage,
                &host.run_id,
                host.clock.as_ref(),
                &host.redactor,
            )
            .observed_by(host.observer.as_deref());
            if let Err(source) = log.record(Some(&self.node), payload).await {
                self.left_unrecorded(RunToolError::from(source));
            }
        }
    }
}

#[async_trait]
impl PolicyBroker for EnginePolicyBroker {
    async fn authorize_write(&self, session: &SessionId, paths: &[PathBuf]) -> WriteDecision {
        let fence = self.fence.read().unwrap_or_else(|e| e.into_inner()).clone();
        let canonical_confinement = canonicalize_confinement(&self.confinement);
        let mut refusals: Vec<Refusal> = Vec::new();
        for path in paths {
            let Some((refusal, audit_cwd)) =
                self.judge_write_path(&fence, &canonical_confinement, path)
            else {
                continue;
            };
            let target = shown(&refusal.target, &audit_cwd);
            self.record_write_refusal(session, target).await;
            refusals.push(refusal);
        }
        match format_refusals(&refusals, self.naming) {
            Some(reason) => WriteDecision::Deny { reason },
            None => WriteDecision::Allow,
        }
    }

    async fn authorize_command(
        &self,
        _session: &SessionId,
        command: &str,
        args: &[String],
        _cwd: &Path,
    ) -> CommandDecision {
        let rendered = if args.is_empty() {
            command.to_string()
        } else {
            format!("{command} {}", args.join(" "))
        };
        match crate::permissions::command_violation(&rendered, self.permissions.as_ref()) {
            Some(violation) => {
                let reason = command_denied_reason(&violation.command);
                CommandDecision::Deny { reason }
            }
            None => CommandDecision::Allow,
        }
    }

    async fn on_file_written(&self, _session: &SessionId, paths: &[PathBuf]) {
        let mut written = self.written.lock().unwrap_or_else(|e| e.into_inner());
        for path in paths {
            let rel = path
                .strip_prefix(&self.cwd)
                .or_else(|_| path.strip_prefix(&self.canonical_cwd))
                .unwrap_or(path)
                .to_path_buf();
            if !written.contains(&rel) {
                written.push(rel);
            }
        }
    }
}

fn command_denied_reason(command: &str) -> String {
    format!("command `{command}` denied by permissions policy")
}

/// Every write these sessions were refused, in the order the log holds
/// them. Refusals are read from the log only, so this is the one place
/// they are derived.
pub fn refused_writes(events: &[StoredEvent], sessions: &[SessionId]) -> Vec<ToolTarget> {
    events
        .iter()
        .filter_map(|stored| match stored.payload() {
            Some(EventPayload::Session(SessionEvent::WriteRefused(refused)))
                if sessions.contains(&refused.session_id) =>
            {
                Some(refused.target.clone())
            }
            _ => None,
        })
        .collect()
}

/// Takes any unrecorded audit error from `policy` or `run_tools` and names
/// its storage cause.
pub(crate) fn unrecorded_storage_cause(
    policy: Option<&EnginePolicyBroker>,
    run_tools: Option<&RunToolsSession>,
) -> Option<StorageError> {
    let error = policy
        .and_then(EnginePolicyBroker::take_unrecorded)
        .or_else(|| run_tools.and_then(RunToolsSession::take_unrecorded))?;
    match error {
        RunToolError::Storage { source } => Some(source),
        RunToolError::Unredactable { kind } => {
            Some(StorageError::Unredactable(Unredactable { kind }))
        }
        _ => None,
    }
}

/// A refused path as the log keeps it: relative to the work when it is
/// under it, because the log records what changed in the worktree, not
/// where the worktree sits on this host.
fn shown(target: &Path, cwd: &Path) -> ToolTarget {
    ToolTarget::of_path(target.strip_prefix(cwd).unwrap_or(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_core::fence::Advice;
    use yunta_core::port::PermissionProfile;
    use yunta_core::protected::Protected;
    use yunta_core::{CommandPermissions, ConfinementInput, EditSandbox, RunId};

    fn broker(
        cwd: &Path,
        allowed: Option<Vec<&str>>,
        permissions: Option<PermissionsConfig>,
    ) -> EnginePolicyBroker {
        let is_scoped = allowed.is_some();
        let fence = Fence {
            allowed: allowed.map(|globs| globs.into_iter().map(Into::into).collect()),
            advice: Advice::ReportFinding,
        };
        let confinement = Confinement::of(ConfinementInput {
            profile: PermissionProfile::Edit,
            edit: EditSandbox::default(),
            scoped: is_scoped,
            checkout: cwd,
            protected: Arc::new(Protected::default()),
            git_register: None,
            shared_dirs: &[],
            artifact_dir: None,
            network: true,
        })
        .unwrap();
        EnginePolicyBroker::new(
            fence,
            confinement,
            permissions,
            cwd.to_path_buf(),
            ToolNaming::McpPrefixed,
            NodeId::from_static("node"),
            None,
        )
    }

    #[test]
    fn a_refusal_the_log_could_not_keep_is_taken_once_with_its_cause() {
        let dir = tempfile::tempdir().unwrap();
        let broker = broker(dir.path(), Some(vec!["src/**"]), None);
        broker.left_unrecorded(RunToolError::Storage {
            source: StorageError::Append {
                run_id: RunId::from("run-test"),
                source: "audit storage is down".into(),
            },
        });
        assert!(unrecorded_storage_cause(Some(&broker), None).is_some());
        assert!(unrecorded_storage_cause(Some(&broker), None).is_none());
    }

    #[tokio::test]
    async fn authorize_write_and_set_fence_enforce_live_scope() {
        let dir = tempfile::tempdir().unwrap();
        let broker = broker(dir.path(), Some(vec!["src/**"]), None);
        let session = SessionId::from("sess-1");

        assert_eq!(
            broker
                .authorize_write(&session, &[PathBuf::from("src/lib.rs")])
                .await,
            WriteDecision::Allow
        );
        assert!(matches!(
            broker
                .authorize_write(&session, &[PathBuf::from("docs/readme.md")])
                .await,
            WriteDecision::Deny { .. }
        ));

        broker.set_fence(Fence {
            allowed: Some(vec!["src/**".into(), "docs/**".into()]),
            advice: Advice::ReportFinding,
        });
        assert_eq!(
            broker
                .authorize_write(&session, &[PathBuf::from("docs/readme.md")])
                .await,
            WriteDecision::Allow
        );
    }

    #[tokio::test]
    async fn authorize_command_and_on_file_written_enforce_permissions_and_track_paths() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = PermissionsConfig {
            commands: Some(CommandPermissions {
                allow: Vec::new(),
                deny: vec!["sudo *".to_string()],
            }),
            ..Default::default()
        };
        let broker = broker(dir.path(), None, Some(permissions));
        let session = SessionId::from("sess-1");

        assert_eq!(
            broker
                .authorize_command(&session, "cargo", &["test".to_string()], dir.path())
                .await,
            CommandDecision::Allow
        );
        assert!(matches!(
            broker
                .authorize_command(&session, "sudo", &["rm".to_string()], dir.path())
                .await,
            CommandDecision::Deny { .. }
        ));

        broker
            .on_file_written(
                &session,
                &[dir.path().join("src/a.rs"), PathBuf::from("src/a.rs")],
            )
            .await;
        assert_eq!(broker.take_written_paths(), vec![PathBuf::from("src/a.rs")]);
        assert!(broker.take_written_paths().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn authorize_write_denies_symlink_escapes_and_protected_targets() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_sub = outside.path().join("sub");
        std::fs::create_dir_all(&outside_sub).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::os::unix::fs::symlink(&outside_sub, dir.path().join("src/escape")).unwrap();
        std::os::unix::fs::symlink("../.claude", dir.path().join("src/to_claude")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("missing/sub"),
            dir.path().join("src/dangling"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("target.txt"),
            dir.path().join("src/leaf.txt"),
        )
        .unwrap();

        let broker = broker(dir.path(), Some(vec!["src/**"]), None);
        let session = SessionId::from("sess-sym");

        for bad in [
            "src/escape/pwned.txt",
            "src/escape/../pwned.txt",
            "src/dangling/../pwned.txt",
            "src/to_claude/settings.json",
            "src/to_claude/../src/ok.txt",
            "src/leaf.txt",
        ] {
            assert!(
                matches!(
                    broker
                        .authorize_write(&session, &[PathBuf::from(bad)])
                        .await,
                    WriteDecision::Deny { .. }
                ),
                "expected deny for {bad}"
            );
        }
        assert_eq!(
            broker
                .authorize_write(&session, &[PathBuf::from("src/real.rs")])
                .await,
            WriteDecision::Allow
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn authorize_write_allows_canonical_target_for_symlinked_cwd() {
        let root = tempfile::tempdir().unwrap();
        let real_parent = root.path().join("real");
        let link_parent = root.path().join("link");
        let real_repo = real_parent.join("repo");
        std::fs::create_dir_all(real_repo.join("src")).unwrap();
        std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
        let broker = broker(&link_parent.join("repo"), Some(vec!["src/**"]), None);
        let session = SessionId::from("sess-canon");

        let canonical_ok = std::fs::canonicalize(&real_repo)
            .unwrap()
            .join("src/ok.txt");
        assert_eq!(
            broker.authorize_write(&session, &[canonical_ok]).await,
            WriteDecision::Allow
        );
        let outside_abs = root.path().join("outside/x.txt");
        assert!(matches!(
            broker.authorize_write(&session, &[outside_abs]).await,
            WriteDecision::Deny { .. }
        ));
    }
}
