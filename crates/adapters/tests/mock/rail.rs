//! The in-memory `PolicyBroker` judge a fixture's effects are checked by,
//! and the fence tests that a session's writes are refused or allowed through it.

use super::*;

/// A [`PolicyBroker`] that judges writes by a session's fence and confinement
/// and records every path reported via [`PolicyBroker::on_file_written`].
struct JudgeBroker {
    fence: Fence,
    worktree: PathBuf,
    confinement: Confinement,
}

#[async_trait::async_trait]
impl PolicyBroker for JudgeBroker {
    async fn authorize_write(&self, _session: &SessionId, paths: &[PathBuf]) -> WriteDecision {
        for path in paths {
            if let Verdict::Refused(refusal) =
                self.fence.judge(&self.worktree, path, &self.confinement)
            {
                let reason = format!("write refused: {refusal:?}");
                return WriteDecision::Deny { reason };
            }
        }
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

/// Builds a [`PolicyBroker`] judging writes against `req`'s fence and confinement.
pub(super) fn judged(req: &SessionOpenRequest, _driver: &MockDriver) -> Arc<dyn PolicyBroker> {
    Arc::new(JudgeBroker {
        fence: req.fence.clone(),
        worktree: req.cwd.clone(),
        confinement: req.confinement.clone(),
    })
}

/// The session asks the [`PolicyBroker`] before each write, so writes inside
/// the fence land and writes outside the fence are refused.
#[tokio::test]
async fn a_fixture_effect_outside_the_fence_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = MockDriver::from_yaml(
        r#"
effects:
  - { path: src/lib.rs, content: "pub fn hello() {}\n" }
  - { path: outside/scope.rs, content: "should never land" }
outcome: { type: completed, summary: "done" }
"#,
    )
    .unwrap();

    let mut req = request(dir.path().to_path_buf());
    req.fence = Fence {
        allowed: Some(vec!["src/**".into()]),
        advice: Advice::ReportFinding,
    };
    confine(
        &mut req,
        PermissionProfile::Edit,
        EditSandbox::default(),
        true,
        true,
    )
    .unwrap();
    let broker = judged(&req, &fixture);
    let session = fixture.open_session(req, broker).await.unwrap();
    drain(session).await;

    assert!(dir.path().join("src/lib.rs").exists());
    assert!(!dir.path().join("outside/scope.rs").exists());
}

/// A filesystem sandbox keeps a write out without a word, as a CLI's own
/// sandbox does: the effect is left unwritten and unreported, and the
/// session goes on to its outcome.
#[tokio::test]
async fn a_filesystem_fence_leaves_the_denied_effect_unwritten_and_unreported() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let denied = outside.path().join("scope.rs");
    let fixture = MockDriver::from_yaml(&format!(
        r#"
effects:
  - {{ path: "{}", content: "should never land" }}
outcome: {{ type: completed, summary: "done" }}
"#,
        denied.display()
    ))
    .unwrap()
    .narrowed(Capabilities {
        fence: FenceLevel::Filesystem,
        ..Capabilities::default()
    });

    let session = fixture
        .open_session(request(dir.path().to_path_buf()), allow_all_broker())
        .await
        .unwrap();
    let events = drain(session).await;

    assert!(!denied.exists(), "the denied write landed: {denied:?}");
    assert!(
        events.iter().all(|e| matches!(
            e,
            AgentEvent::SessionOpened { .. } | AgentEvent::Completed { .. }
        )),
        "the sandbox reports nothing for the write it kept out: {events:?}"
    );
    assert!(matches!(
        events.last().unwrap(),
        AgentEvent::Completed { result } if result.summary == "done"
    ));
}
