//! Persistent `SubprocessSession` runtime that exits immediately before
//! `send_turn` writes, used to verify `SessionDied` + `stderr_tail` recovery.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use yunta_core::port::{
    AgentEvent, AgentSession, ProbeReport, ProviderRuntime, SessionOpenRequest,
};
use yunta_core::process::stream::StreamGuard;
use yunta_core::process::subprocess::{self, Launch, LaunchInput, LineParser};
use yunta_core::process::SearchPath;
use yunta_core::{AdapterId, Capabilities, Result};

struct NoopParser;

impl LineParser for NoopParser {
    fn parse(&mut self, _line: &str) -> Vec<AgentEvent> {
        Vec::new()
    }
}

pub(super) struct DeadPersistentRuntime {
    id: &'static AdapterId,
    script: &'static str,
}

impl DeadPersistentRuntime {
    pub(super) fn new(script: &'static str) -> Self {
        static ID: AdapterId = AdapterId::from_static("dead-persistent");
        Self { id: &ID, script }
    }
}

#[async_trait]
impl ProviderRuntime for DeadPersistentRuntime {
    fn id(&self) -> &'static AdapterId {
        self.id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    async fn probe(&self, _search_path: &SearchPath) -> Result<ProbeReport> {
        Ok(ProbeReport::Healthy { version: None })
    }

    async fn open_session(&self, req: SessionOpenRequest) -> Result<Box<dyn AgentSession>> {
        let mut session = subprocess::open(Launch {
            adapter: self.id,
            binary: Path::new("/bin/sh"),
            search_path: &req.search_path,
            args: vec!["-c".into(), self.script.into()],
            cwd: &req.cwd,
            env: &req.env,
            mark: &req.mark,
            input: LaunchInput::Persistent,
            parser: Box::new(NoopParser),
            guard: StreamGuard::default(),
            held: None,
        })
        .await?;
        session.allow_exit(Duration::from_secs(10)).await;
        Ok(Box::new(session))
    }
}
