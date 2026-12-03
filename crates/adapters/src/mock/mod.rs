//! The `mock` adapter — a first-class adapter, not a test helper: it
//! reproduces sessions from YAML fixtures (a script of events plus
//! filesystem effects), with injectable failures and latency, so the
//! engine's whole cycle — tasks, degradation, cancellation, resume,
//! parallelism — is testable without an LLM, and a workflow can be tried
//! without spending a token. A fixture scripts every session of a run in
//! spawn order; see [`MockFixture`].
//!
//! A fixture names the CLI it stands for. The mock plans each launch with
//! that CLI's own planner, so its argv, mounts, sandbox and coverage are the
//! ones the real adapter builds, and it prints each step as that CLI prints
//! it and reads the lines back with that CLI's reader.
//!
//! Spawning a session is claiming a script and handing it to
//! [`script::play`], which owns everything after that: the adapter
//! decides *which* script a request gets and what the session is born
//! with, the player decides what the session then does. What the adapter
//! keeps is the record of what it was asked to mount, which is how an
//! engine test proves a skill, an agent or a run-tools endpoint reached
//! the session without a real CLI.

mod check;
mod claims;
mod effects;
mod error;
mod file_act;
mod fixture;
mod launch;
mod line;
mod run_tool;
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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use yunta_core::port::{
    AgentSession, ProbeReport, ProviderRuntime, RailCodec, RunToolsEndpoint, SessionOpenRequest,
};
use yunta_core::process::subprocess::Held;
use yunta_core::process::SearchPath;
use yunta_core::{
    AdapterError, AdapterId, AdapterSettings, AgentName, Capabilities, ConfigLayer, EditSandbox,
    FenceLevel, ModelName, Result, ScopeGlob, SessionId,
};

use crate::session::typed_settings;
use claims::Claims;
use session::{MockShared, SessionShared};

/// The id config names this adapter by.
pub static ID: AdapterId = AdapterId::from_static("mock");

/// The start of every session id the mock opens. A run whose log holds
/// such an id was driven by the mock.
pub const MOCK_SESSION_PREFIX: &str = "mock-session-";

/// The name of the file a mock keeps its claims in, when its caller keeps them.
pub const CLAIMS_FILE: &str = "mock-claims.json";

pub struct MockAdapter {
    fixture: MockFixture,
    /// The settings the adapter was built with. The planner of the
    /// fixture's CLI reads them for every session, as the real adapter does.
    settings: AdapterSettings,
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
    /// The argv each opened session's launch plan gives its CLI, in open order.
    argvs_seen: Mutex<Vec<Vec<String>>>,
    /// How many times its service was probed.
    probes: AtomicU64,
}

impl MockAdapter {
    /// One adapter for a fixture, built with default settings.
    pub fn new(fixture: MockFixture) -> Self {
        Self::with_settings(fixture, AdapterSettings::default())
    }

    /// One adapter for a fixture, built with the settings a real adapter of
    /// that CLI would be given.
    pub fn with_settings(fixture: MockFixture, settings: AdapterSettings) -> Self {
        let capabilities = fixture.dialect().capabilities();
        let claims = Mutex::new(Claims::fresh(fixture.sessions.len()));
        let shared = Arc::new(MockShared {
            fixture: fixture.clone(),
            capabilities,
            claims,
            turns_seen: Mutex::new(Vec::new()),
            prompts_seen: Mutex::new(Vec::new()),
            interrogated: Arc::new(AtomicBool::new(false)),
        });
        Self {
            fixture,
            settings,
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

    /// The same mock, answering with `capabilities` instead of its dialect's,
    /// for a test of how the engine copes with a narrower CLI.
    pub fn narrowed(mut self, capabilities: Capabilities) -> Self {
        let claims = std::mem::replace(
            &mut *self.shared.claims.lock().unwrap_or_else(|e| e.into_inner()),
            Claims::fresh(0),
        );
        self.shared = Arc::new(MockShared {
            fixture: self.fixture.clone(),
            capabilities,
            claims: Mutex::new(claims),
            turns_seen: Mutex::new(Vec::new()),
            prompts_seen: Mutex::new(Vec::new()),
            interrogated: Arc::clone(&self.shared.interrogated),
        });
        self
    }

    /// Whether any session this adapter opened was asked how it exited.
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

    /// One adapter from a fixture that names no run directory — every
    /// caller with a run in hand goes through [`MockFixture::parse`]
    /// instead, and a fixture that names a directory is refused here.
    pub fn from_yaml(yaml: &str) -> std::result::Result<Self, FixtureError> {
        Ok(Self::new(MockFixture::parse_without_a_run(yaml)?))
    }
}

#[async_trait]
impl ProviderRuntime for MockAdapter {
    fn id(&self) -> &'static AdapterId {
        &ID
    }

    fn capabilities(&self) -> Capabilities {
        self.shared.capabilities
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        self.fixture.dialect().own_config()
    }

    fn edit_sandbox(&self) -> EditSandbox {
        self.fixture.dialect().edit_sandbox(&self.settings)
    }

    /// The settings are read the way the fixture's CLI reads them, so a key
    /// it does not know is an error here, as it is for the real adapter. The
    /// fixture is the CLI, so nothing is looked up on the search path.
    async fn probe(&self, _search_path: &SearchPath) -> Result<ProbeReport> {
        typed_settings::<serde::de::IgnoredAny>(
            &ID,
            self.settings.adapter_settings.as_ref(),
            self.fixture.dialect().known_settings(),
        )?;
        Ok(ProbeReport::Healthy {
            version: Some("mock-0.1".to_string()),
        })
    }

    /// Down for as many probes as the fixture says, then up.
    async fn reachable(
        &self,
        _req: &SessionOpenRequest,
        _shell: &std::collections::BTreeMap<String, String>,
    ) -> Option<bool> {
        let probed = self.probes.fetch_add(1, Ordering::SeqCst);
        Some(probed >= u64::from(self.fixture.service_down_for))
    }

    async fn open_session(&self, req: SessionOpenRequest) -> Result<Box<dyn AgentSession>> {
        self.open_scripted(req, None)
    }

    /// Opens a session under `session` id and records `resumes_seen`, so Turn 1
    /// emits `SessionOpened { session_id: session, .. }` and plays the next
    /// matching script.
    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
    ) -> Result<Box<dyn AgentSession>> {
        record(&self.resumes_seen, session.clone());
        self.open_scripted(req, Some(session.clone()))
    }

    /// The mounts the fixture's CLI would make for this request, as a plan
    /// makes them. A request the CLI would refuse has none.
    fn staged_paths(&self, req: &SessionOpenRequest) -> Vec<PathBuf> {
        self.plan(req, None)
            .map(|plan| plan.mounts.staged())
            .unwrap_or_default()
    }

    /// The codec of the fixture's CLI, for a fixture whose fence is judged per
    /// tool call; there is no codec otherwise.
    fn rail_codec(&self) -> Option<&dyn RailCodec> {
        match self.shared.capabilities.fence {
            FenceLevel::ToolCalls => self.fixture.dialect().rail_codec(),
            FenceLevel::None | FenceLevel::Filesystem => None,
        }
    }
}

impl MockAdapter {
    /// Plans the launch this request asks for, reserves a session slot,
    /// installs mounts and scratch files, and returns a [`MockSession`](session::MockSession).
    fn open_scripted(
        &self,
        req: SessionOpenRequest,
        resume_as: Option<SessionId>,
    ) -> Result<Box<dyn AgentSession>> {
        let plan = self.plan(&req, resume_as.as_ref())?;
        let session_id = self
            .shared
            .claims
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve(resume_as)?;
        if let Err(err) = plan.write_scratch(&ID) {
            self.shared
                .claims
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel_reservation();
            return Err(err);
        }
        let held: Box<dyn Held> = match plan.mounts.install(&ID) {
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
        self.record_mount(&req);
        record(&self.argvs_seen, plan.args);
        Ok(session::open(SessionShared {
            adapter: Arc::clone(&self.shared),
            session_id,
            req,
            coverage: plan.coverage,
            checkout: plan.checkout,
            held,
        }))
    }

    /// Whether this mock's CLI judges each write as the session makes it, by
    /// asking the engine's rail.
    fn asks_per_write(&self) -> bool {
        self.shared.capabilities.fence == FenceLevel::ToolCalls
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
fn claim_script(fixture: &MockFixture, claims: &Mutex<Claims>, prompt: &str) -> Result<usize> {
    let mut claims = claims.lock().unwrap_or_else(|e| e.into_inner());
    let index = match named(fixture, claims.consumed(), prompt)? {
        Some(index) => index,
        None => unnamed(fixture, claims.consumed()).ok_or_else(|| AdapterError::Adapter {
            adapter: ID.clone(),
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
fn named<'a>(fixture: &'a MockFixture, consumed: &[bool], prompt: &str) -> Result<Option<usize>> {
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
            adapter: ID.clone(),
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

/// The mock standing in for every adapter the config names, so the
/// same workflow resolves the same runners with no LLM behind them.
pub fn registry(
    config: &ConfigLayer,
    mock: Arc<MockAdapter>,
) -> HashMap<AdapterId, Arc<dyn ProviderRuntime>> {
    let mut adapters: HashMap<AdapterId, Arc<dyn ProviderRuntime>> = HashMap::new();
    adapters.insert(ID.clone(), mock.clone());
    if let Some(runners) = &config.runners {
        for candidate in runners.values().flatten() {
            adapters
                .entry(candidate.adapter.clone())
                .or_insert_with(|| mock.clone());
        }
    }
    adapters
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
