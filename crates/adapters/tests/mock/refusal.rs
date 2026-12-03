//! A write the policy broker denies, and the session that asked for it.

use super::*;

struct DenyAllBroker;

#[async_trait::async_trait]
impl PolicyBroker for DenyAllBroker {
    async fn authorize_write(&self, _session: &SessionId, _paths: &[PathBuf]) -> WriteDecision {
        WriteDecision::Deny {
            reason: "denied by broker".to_string(),
        }
    }

    async fn authorize_command(
        &self,
        _session: &SessionId,
        _command: &str,
        _args: &[String],
        _cwd: &Path,
    ) -> CommandDecision {
        CommandDecision::Deny {
            reason: "denied by broker".to_string(),
        }
    }

    async fn on_file_written(&self, _session: &SessionId, _paths: &[PathBuf]) {}
}

/// A write the policy broker denies is skipped, and the session does not
/// fail for it: the refusal is the write's answer, not a session error.
#[tokio::test]
async fn a_write_the_broker_denies_is_skipped_not_a_failed_session() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = MockDriver::from_yaml(
        "effects:\n  - { path: src/lib.rs, content: \"x\" }\noutcome: { type: completed, summary: done }\n",
    )
    .unwrap();
    let req = request(dir.path().to_path_buf());
    let events = drain(
        fixture
            .open_session(req, Arc::new(DenyAllBroker))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        !matches!(events.last(), Some(AgentEvent::Failed { .. })),
        "{events:?}"
    );
    assert!(!dir.path().join("src/lib.rs").exists());
}
