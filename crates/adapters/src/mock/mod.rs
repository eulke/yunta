//! The `mock` driver — a first-class driver, not a test helper: it
//! reproduces sessions from YAML fixtures (a script of events plus
//! filesystem effects), with injectable failures and latency, so the
//! engine's whole cycle — tasks, degradation, cancellation, resume,
//! parallelism — is testable without an LLM, and a workflow can be tried
//! without spending a token. A fixture scripts every session of a run in
//! spawn order; see [`MockFixture`].
//!
//! Spawning a session is claiming a script and handing it to
//! [`script::play`], which owns everything after that: the driver
//! decides *which* script a request gets and what the session is born
//! with, the player decides what the session then does. What the driver
//! keeps is the record of what it was asked to mount, which is how an
//! engine test proves a skill, an agent or a run-tools endpoint reached
//! the session without a real CLI.

mod check;
mod claims;
mod effects;
mod error;
mod file_act;
mod fixture;
mod line;
mod registry;
mod run_tool;

pub use registry::registry;
mod script;
mod session;
mod stand_in;
mod stops;
mod word;

pub use file_act::FileAct;
pub use fixture::{
    FixtureError, KillBehavior, MockEffect, MockFixture, MockOutcome, MockStep, OnInterrupt,
    RunPaths, SessionScript, ToolExpectation, TurnScript,
};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::Deserialize;
use yunta_core::port::{
    AgentSession, PolicyBroker, ProbeReport, ProviderRuntime, RunToolsEndpoint, SessionOpenRequest,
};
use yunta_core::process::subprocess::Held;
use yunta_core::process::SearchPath;
use yunta_core::{
    AdapterError, AgentName, Capabilities, EditSandbox, FenceLevel, ModelName, ProviderConfig,
    ProviderId, ProviderProtocol, Result, ScopeGlob, SessionId, TieredCapabilities,
};

use crate::action::Checkout;
use crate::driver::ProtocolDriver;
use crate::mount::MountPlan;
use crate::session::typed_settings;
use claims::Claims;
use session::{MockShared, SessionShared};

/// The id config names this driver by.
pub static ID: ProviderId = ProviderId::from_static("mock");

/// The start of every session id the mock opens. A run whose log holds
/// such an id was driven by the mock.
pub const MOCK_SESSION_PREFIX: &str = "mock-session-";

/// The name of the file a mock keeps its claims in, when its caller keeps them.
pub const CLAIMS_FILE: &str = "mock-claims.json";

/// Typed `settings:` accepted by [`MockDriver`].
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MockSettings {
    sandbox: EditSandbox,
}

const KNOWN_SETTINGS: &[&str] = &["sandbox"];

pub struct MockDriver {
    id: ProviderId,
    fixture: MockFixture,
    config: ProviderConfig,
    /// Shared state handed to opened [`MockSession`](session::MockSession)s.
    shared: Arc<MockShared>,
    /// Every opened session's `req.skills`, in open order.
    skills_seen: Mutex<Vec<Vec<PathBuf>>>,
    /// Every opened session's `req.agent`, in open order.
    agents_seen: Mutex<Vec<Option<AgentName>>>,
    /// Every opened session's `req.model`, in open order.
    models_seen: Mutex<Vec<Option<ModelName>>>,
    /// Every `resume_session()`'s session id, in call order.
    resumes_seen: Mutex<Vec<SessionId>>,
    /// Every session's `req.run_tools_endpoint`, in open order.
    endpoints_seen: Mutex<Vec<Option<RunToolsEndpoint>>>,
    /// Every session's `req.artifact_dir`, in open order.
    artifact_dirs_seen: Mutex<Vec<Option<PathBuf>>>,
    /// Every request a session was opened with, in open order.
    requests_seen: Mutex<Vec<SessionOpenRequest>>,
    /// The argv each opened session's launch recorded, in open order.
    argvs_seen: Mutex<Vec<Vec<String>>>,
    /// How many times its service was probed.
    probes: AtomicU64,
}

impl MockDriver {
    fn default_capabilities(fixture: &MockFixture) -> Capabilities {
        Capabilities {
            resume_session: true,
            fence: FenceLevel::ToolCalls,
            permission_profiles: true,
            custom_agents: true,
            usage_reporting: true,
            skills: true,
            run_tools: true,
            network_isolation: true,
            mid_session_token_cap: true,
            tool_naming: fixture.tool_naming,
        }
    }

    /// One driver for a fixture, built with default config.
    pub fn new(fixture: MockFixture) -> Self {
        Self::with_id(ID.clone(), fixture, ProviderConfig::default())
    }

    /// One driver for a fixture, built with the provider config it should use.
    pub fn with_config(fixture: MockFixture, config: ProviderConfig) -> Self {
        Self::with_id(ID.clone(), fixture, config)
    }

    /// One driver for a custom provider id, fixture, and provider config.
    pub fn with_id(id: ProviderId, fixture: MockFixture, config: ProviderConfig) -> Self {
        let capabilities = Self::default_capabilities(&fixture);
        let tiered_capabilities = TieredCapabilities::fixed(capabilities);
        let claims = Mutex::new(Claims::fresh(fixture.sessions.len()));
        let shared = Arc::new(MockShared {
            provider: id.clone(),
            fixture: fixture.clone(),
            tiered_capabilities,
            claims,
            turns_seen: Mutex::new(Vec::new()),
            prompts_seen: Mutex::new(Vec::new()),
            interrogated: Arc::new(AtomicBool::new(false)),
        });
        Self {
            id,
            fixture,
            config,
            shared,
            skills_seen: Mutex::new(Vec::new()),
            agents_seen: Mutex::new(Vec::new()),
            models_seen: Mutex::new(Vec::new()),
            resumes_seen: Mutex::new(Vec::new()),
            endpoints_seen: Mutex::new(Vec::new()),
            artifact_dirs_seen: Mutex::new(Vec::new()),
            requests_seen: Mutex::new(Vec::new()),
            argvs_seen: Mutex::new(Vec::new()),
            probes: AtomicU64::new(0),
        }
    }

    /// The same mock, answering with fixed `capabilities`, for a test of how
    /// the engine copes with a narrower provider.
    pub fn narrowed(self, capabilities: Capabilities) -> Self {
        self.with_tiered_capabilities(TieredCapabilities::fixed(capabilities))
    }

    /// The same mock, answering with explicit two-tier capabilities (`minimum`
    /// and optional session-negotiated capabilities).
    pub fn with_tiered_capabilities(mut self, tiered_capabilities: TieredCapabilities) -> Self {
        let claims = std::mem::replace(
            &mut *self.shared.claims.lock().unwrap_or_else(|e| e.into_inner()),
            Claims::fresh(0),
        );
        self.shared = Arc::new(MockShared {
            provider: self.id.clone(),
            fixture: self.fixture.clone(),
            tiered_capabilities,
            claims: Mutex::new(claims),
            turns_seen: Mutex::new(Vec::new()),
            prompts_seen: Mutex::new(Vec::new()),
            interrogated: Arc::clone(&self.shared.interrogated),
        });
        self
    }

    /// Whether any session this driver opened was asked how it exited.
    pub fn interrogated(&self) -> bool {
        self.shared.interrogated.load(Ordering::SeqCst)
    }

    /// The scripts no Turn 1 claimed, by index in the fixture — what a test
    /// asserts is empty once a run ran every session it scripted.
    pub fn unconsumed(&self) -> Vec<usize> {
        let claims = self.shared.claims.lock().unwrap_or_else(|e| e.into_inner());
        claims
            .consumed()
            .iter()
            .enumerate()
            .filter_map(|(index, claimed)| (!claimed).then_some(index))
            .collect()
    }

    /// One driver from a fixture that names no run directory — every
    /// caller with a run in hand goes through [`MockFixture::parse`]
    /// instead, and a fixture that names a directory is refused here.
    pub fn from_yaml(yaml: &str) -> std::result::Result<Self, FixtureError> {
        Ok(Self::new(MockFixture::parse_without_a_run(yaml)?))
    }
}

#[async_trait]
impl ProtocolDriver for MockDriver {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn protocol(&self) -> ProviderProtocol {
        ProviderProtocol::Mock
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        self.shared.tiered_capabilities
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        Vec::new()
    }

    fn edit_sandbox(&self) -> EditSandbox {
        typed_settings::<MockSettings>(&self.id, self.config.settings.as_ref(), KNOWN_SETTINGS)
            .map(|settings| settings.sandbox)
            .unwrap_or_default()
    }

    fn staged_paths(&self, req: &SessionOpenRequest) -> Vec<PathBuf> {
        MountPlan::of(".claude/skills", req).staged()
    }

    fn validate_settings(&self) -> Result<()> {
        typed_settings::<MockSettings>(&self.id, self.config.settings.as_ref(), KNOWN_SETTINGS)
            .map(|_| ())
    }

    async fn probe(&self, _search_path: &SearchPath) -> Result<ProbeReport> {
        typed_settings::<MockSettings>(&self.id, self.config.settings.as_ref(), KNOWN_SETTINGS)?;
        Ok(ProbeReport::Healthy {
            version: Some("mock-0.1".to_string()),
        })
    }

    async fn reachable(
        &self,
        _req: &SessionOpenRequest,
        _shell: &BTreeMap<String, String>,
    ) -> Option<bool> {
        let probed = self.probes.fetch_add(1, Ordering::SeqCst);
        Some(probed >= u64::from(self.fixture.service_down_for))
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.open_scripted(req, None, broker)
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        record(&self.resumes_seen, session.clone());
        self.open_scripted(req, Some(session.clone()), broker)
    }
}

#[async_trait]
impl ProviderRuntime for MockDriver {
    fn id(&self) -> &ProviderId {
        ProtocolDriver::id(self)
    }

    fn capabilities(&self) -> Capabilities {
        self.shared.tiered_capabilities.minimum
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        ProtocolDriver::tiered_capabilities(self)
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        ProtocolDriver::own_config(self)
    }

    fn edit_sandbox(&self) -> EditSandbox {
        ProtocolDriver::edit_sandbox(self)
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        ProtocolDriver::probe(self, search_path).await
    }

    async fn reachable(
        &self,
        req: &SessionOpenRequest,
        shell: &BTreeMap<String, String>,
    ) -> Option<bool> {
        ProtocolDriver::reachable(self, req, shell).await
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::open_session(self, req, broker).await
    }

    async fn load_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::load_session(self, session, req, broker).await
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::resume_session(self, session, req, broker).await
    }

    fn staged_paths(&self, req: &SessionOpenRequest) -> Vec<PathBuf> {
        ProtocolDriver::staged_paths(self, req)
    }
}

impl MockDriver {
    /// Reserves a session slot, installs skill mounts, and returns a [`MockSession`](session::MockSession).
    fn open_scripted(
        &self,
        req: SessionOpenRequest,
        resume_as: Option<SessionId>,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        let _settings = typed_settings::<MockSettings>(
            &self.id,
            self.config.settings.as_ref(),
            KNOWN_SETTINGS,
        )?;
        let mounts = MountPlan::of(".claude/skills", &req);
        let session_id = self
            .shared
            .claims
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve(resume_as)?;
        let held: Box<dyn Held> = match mounts.install(&self.id) {
            Ok(mounts) => Box::new(mounts),
            Err(err) => {
                self.shared
                    .claims
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .cancel_reservation();
                return Err(err);
            }
        };
        let checkout = Checkout::at(&req.cwd);
        self.record_mount(&req);
        record(&self.argvs_seen, vec![self.id.to_string()]);
        Ok(session::open(SessionShared {
            adapter: Arc::clone(&self.shared),
            session_id,
            req,
            broker,
            checkout,
            held,
        }))
    }

    /// Records what this session was asked to mount, in open order.
    fn record_mount(&self, req: &SessionOpenRequest) {
        record(&self.skills_seen, req.skills.clone());
        record(&self.endpoints_seen, req.run_tools_endpoint.clone());
        record(&self.artifact_dirs_seen, req.artifact_dir.clone());
        record(
            &self.agents_seen,
            req.agent.as_ref().map(|agent| agent.name.clone()),
        );
        record(&self.models_seen, req.model.clone());
        record(&self.requests_seen, req.clone());
    }
}

/// Claims the next matching unconsumed script for Turn 1's `prompt`.
fn claim_script(
    provider: &ProviderId,
    fixture: &MockFixture,
    claims: &Mutex<Claims>,
    prompt: &str,
) -> Result<usize> {
    let mut claims = claims.lock().unwrap_or_else(|e| e.into_inner());
    let index = match named(provider, fixture, claims.consumed(), prompt)? {
        Some(index) => index,
        None => unnamed(fixture, claims.consumed()).ok_or_else(|| AdapterError::Adapter {
            adapter: provider.clone(),
            message: format!(
                "fixture exhausted: {}, none left unconsumed and matching this \
                 request; add a session to the fixture for every session the run \
                 opens",
                surco::text::counted(fixture.sessions.len(), "scripted session"),
            ),
        })?,
    };
    claims.claim(index)?;
    Ok(index)
}

/// The unconsumed script that named this turn's prompt by a substring, if one did.
fn named<'a>(
    provider: &ProviderId,
    fixture: &'a MockFixture,
    consumed: &[bool],
    prompt: &str,
) -> Result<Option<usize>> {
    let matching: Vec<(usize, &'a str)> = fixture
        .sessions
        .iter()
        .enumerate()
        .filter(|(i, _)| consumed.get(*i) != Some(&true))
        .filter_map(|(i, script)| {
            script
                .match_prompt_contains
                .as_deref()
                .filter(|needle| prompt.contains(needle))
                .map(|needle| (i, needle))
        })
        .collect();
    let mut needles: Vec<&str> = matching.iter().map(|(_, needle)| *needle).collect();
    needles.dedup();
    if needles.len() > 1 {
        return Err(AdapterError::Adapter {
            adapter: provider.clone(),
            message: format!(
                "fixture ambiguous: {} unconsumed scripts with different needles match \
                 this request's prompt (`match_prompt_contains`: {}); make the needles \
                 tell them apart",
                matching.len(),
                needles.join(", ")
            ),
        });
    }
    Ok(matching.first().map(|(i, _)| *i))
}

/// The next unconsumed script that never opted into matching by prompt at all,
/// in declaration order.
fn unnamed(fixture: &MockFixture, consumed: &[bool]) -> Option<usize> {
    fixture
        .sessions
        .iter()
        .enumerate()
        .find(|(i, script)| {
            consumed.get(*i) != Some(&true) && script.match_prompt_contains.is_none()
        })
        .map(|(i, _)| i)
}

/// Appends to one of the mock's records of what it was asked.
///
/// A poisoned lock is taken back rather than panicked on: a test thread
/// that already failed must not turn every later session into a second
/// failure with nothing to do with the first.
fn record<T>(into: &Mutex<Vec<T>>, value: T) {
    into.lock().unwrap_or_else(|e| e.into_inner()).push(value);
}

/// One of the mock's records, as a test reads it back.
fn read<T: Clone>(from: &Mutex<Vec<T>>) -> Vec<T> {
    from.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
