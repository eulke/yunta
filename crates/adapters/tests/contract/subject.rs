//! What the contract cases run against: the mock, and the two real adapters
//! driving their scripted stubs.
//!
//! A subject plays one `Script` and reports the events its adapter emitted,
//! the argv its CLI was launched with and the worktree it ran in. A case
//! reads a CLI's flags only through `read_back`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use tokio::signal::unix::{signal, Signal, SignalKind};
use yunta_adapters::{ClaudeCodeAdapter, CodexAdapter, MockDriver};
use yunta_core::port::{AgentEvent, ProviderRuntime, SessionOpenRequest};
use yunta_core::{Capabilities, FenceLevel, ProviderConfig, RunTool, ToolNaming};
use yunta_testkit_core::adapter::{allow_all_broker, drain_turn, turn_request, write_lines};
use yunta_testkit_core::stubs;

use super::read_back::{mock_fixture, read_claude, read_codex};
use super::wire;

/// What one played session produced: the events its adapter emitted, the
/// argv its CLI was launched with, and the worktree it ran in.
#[derive(Debug)]
pub struct Played {
    pub events: Vec<AgentEvent>,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
}

/// One scripted session: the model its CLI reports, what it does, and how
/// its stream ends.
#[derive(Debug, Clone)]
pub struct Script {
    /// The model the CLI reports in its stream; `None` reports none.
    pub model: Option<String>,
    pub steps: Vec<Step>,
    pub outcome: Outcome,
}

/// How a scripted session's stream ends.
#[derive(Debug, Clone)]
pub enum Outcome {
    Completed(String),
    Failed(String),
    /// The stream ends with no terminal line at all.
    Crash,
}

/// One thing a scripted session does before its outcome.
#[derive(Debug, Clone)]
pub enum Step {
    Note(String),
    /// What the session reasons, which its CLI prints and no reader passes on.
    Reasoning(String),
    /// The notice a CLI prints when a request to its service failed and it
    /// tries again on its own; the session goes on.
    RetryNotice,
    ToolUse {
        name: String,
        target: String,
    },
    /// A call to one of the run tools, named the way the CLI names it.
    RunToolCalled(RunTool),
    /// Reading a file, however the CLI goes about it.
    ReadFile(String),
    /// Changing a file, however the CLI goes about it.
    EditFile(String),
    /// Writing a new file, however the CLI goes about it.
    WriteFile(String),
    /// A call to a tool of another MCP server.
    OtherMcp {
        server: String,
        tool: String,
    },
    /// Tokens the session spent: `input` is all it read, and `cached` the part
    /// of that read from the cache, absent when the CLI reports none.
    Usage {
        input: u64,
        output: u64,
        cached: Option<u64>,
    },
    /// The lines of every kind the CLI prints that its stream reader does not
    /// read, each as the CLI writes it, which a reader must tolerate.
    UnknownLine,
    /// A line the CLI prints before its session opens, carrying `text`.
    BeforeOpen(String),
}

/// What an argv asks of its CLI, as its flags say it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asks {
    /// The sandbox the commands run under. A CLI told no sandbox at all
    /// runs them unconfined, which is `danger-full-access`.
    pub sandbox: Option<String>,
    /// Whether the commands may reach the network.
    pub network: bool,
    pub effort: Option<String>,
    pub model: Option<String>,
    /// Whether the CLI loads none of the person's own configuration.
    pub isolated: bool,
    /// The agent's instructions the CLI adds to its own system prompt.
    pub instructions: Option<String>,
}

/// One driver, or the mock standing for one, as the cases drive it.
#[async_trait::async_trait]
pub trait Subject: Sync {
    /// The name a case reports under: `claude_code`, `codex` or `mock`.
    fn name(&self) -> &'static str;

    /// Whether this subject launches a CLI process with flags/settings that
    /// `read_back` can inspect.
    fn reads_cli_flags(&self) -> bool {
        true
    }

    /// Whether this subject stages skills via worktree symlinks.
    fn stages_worktree_skills(&self) -> bool {
        true
    }

    /// Whether this subject discovers its session id from a stdout line
    /// emitted during Turn 1 (rather than during `open_session`).
    fn emits_open_from_turn_stream(&self) -> bool {
        true
    }

    /// The runtime this subject plays, built from `config`.
    fn adapter(&self, config: ProviderConfig) -> Box<dyn ProviderRuntime>;

    /// Plays `script` in `cwd` with `prompt`: the events the adapter emits,
    /// and the argv it was given.
    async fn play_with_prompt(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        prompt: &str,
        script: &Script,
    ) -> Played;

    /// Plays `script` in `cwd`: the events the adapter emits, and the argv
    /// it was given.
    async fn play(&self, cwd: &Path, req: SessionOpenRequest, script: &Script) -> Played {
        self.play_with_prompt(cwd, req, "do the thing", script)
            .await
    }

    /// Plays multiple sequential turns on a single opened `AgentSession`.
    async fn play_turns(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        turns: &[Script],
    ) -> Vec<Played>;

    /// What a played session asks of its CLI, read back from its argv and
    /// from the worktree it ran in.
    fn read_back(&self, played: &Played) -> Asks;

    /// The version the subject's CLI reports when it is probed.
    fn version(&self) -> &'static str;

    /// The capabilities the subject's CLI declares.
    fn expected_capabilities(&self) -> Capabilities;

    /// The environment variable that sets `knob` of the scripted CLI, the
    /// name its stub reads it under.
    fn stub_var(&self, knob: &str) -> String;
}

/// The mock adapter, playing each script as a claude-code session.
pub struct MockSubject;

/// The real claude-code adapter, driving its scripted stub.
pub struct ClaudeCodeSubject;

/// The real codex adapter, driving its scripted stub.
pub struct CodexSubject;

#[async_trait::async_trait]
impl Subject for MockSubject {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn reads_cli_flags(&self) -> bool {
        false
    }

    fn adapter(&self, config: ProviderConfig) -> Box<dyn ProviderRuntime> {
        Box::new(MockDriver::with_config(mock_fixture(&[idle()]), config))
    }

    async fn play_with_prompt(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        prompt: &str,
        script: &Script,
    ) -> Played {
        let mock = MockDriver::new(mock_fixture(std::slice::from_ref(script)));
        let mut session = mock
            .open_session(req, allow_all_broker())
            .await
            .expect("the scripted session opens");
        let turn = session
            .send_turn(turn_request(prompt))
            .await
            .expect("the turn starts");
        let events = drain_turn(turn).await;
        let argv = mock.argvs_seen().into_iter().next().unwrap_or_default();
        let cwd = cwd.to_path_buf();
        Played { events, argv, cwd }
    }

    async fn play_turns(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        turns: &[Script],
    ) -> Vec<Played> {
        let mock = MockDriver::new(mock_fixture(turns));
        let mut session = mock
            .open_session(req, allow_all_broker())
            .await
            .expect("the scripted session opens");
        let argv = mock.argvs_seen().into_iter().next().unwrap_or_default();
        let mut played = Vec::with_capacity(turns.len());
        for i in 0..turns.len() {
            let turn = session
                .send_turn(turn_request(format!("turn {}", i + 1)))
                .await
                .expect("the turn starts");
            let events = drain_turn(turn).await;
            played.push(Played {
                events,
                argv: argv.clone(),
                cwd: cwd.to_path_buf(),
            });
        }
        played
    }

    fn read_back(&self, _played: &Played) -> Asks {
        Asks {
            sandbox: None,
            network: true,
            effort: None,
            model: None,
            isolated: false,
            instructions: None,
        }
    }

    fn version(&self) -> &'static str {
        "mock-0.1"
    }

    fn expected_capabilities(&self) -> Capabilities {
        mock_capabilities()
    }

    fn stub_var(&self, knob: &str) -> String {
        panic!("the mock plays no process, so it has no `{knob}` knob")
    }
}

#[async_trait::async_trait]
impl Subject for ClaudeCodeSubject {
    fn name(&self) -> &'static str {
        "claude_code"
    }

    fn adapter(&self, mut config: ProviderConfig) -> Box<dyn ProviderRuntime> {
        catch_interrupt();
        if config.command.is_none() {
            config.command = Some(stubs::claude_code());
        }
        Box::new(ClaudeCodeAdapter::new(&config))
    }

    async fn play_with_prompt(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        prompt: &str,
        script: &Script,
    ) -> Played {
        play_stub(self, cwd, req, prompt, &[wire::claude_lines(script)])
            .await
            .into_iter()
            .next()
            .expect("one turn played")
    }

    async fn play_turns(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        turns: &[Script],
    ) -> Vec<Played> {
        let turn_lines: Vec<Vec<String>> = turns.iter().map(wire::claude_lines).collect();
        play_stub(self, cwd, req, "turn", &turn_lines).await
    }

    fn read_back(&self, played: &Played) -> Asks {
        read_claude(played)
    }

    fn version(&self) -> &'static str {
        "2.1.296"
    }

    fn expected_capabilities(&self) -> Capabilities {
        claude_capabilities()
    }

    fn stub_var(&self, knob: &str) -> String {
        format!("CLAUDE_STUB_{knob}")
    }
}

#[async_trait::async_trait]
impl Subject for CodexSubject {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn adapter(&self, mut config: ProviderConfig) -> Box<dyn ProviderRuntime> {
        catch_interrupt();
        if config.command.is_none() {
            config.command = Some(stubs::codex());
        }
        Box::new(CodexAdapter::new(&config))
    }

    async fn play_with_prompt(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        prompt: &str,
        script: &Script,
    ) -> Played {
        play_stub(self, cwd, req, prompt, &[wire::codex_lines(script)])
            .await
            .into_iter()
            .next()
            .expect("one turn played")
    }

    async fn play_turns(
        &self,
        cwd: &Path,
        req: SessionOpenRequest,
        turns: &[Script],
    ) -> Vec<Played> {
        let turn_lines: Vec<Vec<String>> = turns.iter().map(wire::codex_lines).collect();
        play_stub(self, cwd, req, "turn", &turn_lines).await
    }

    fn read_back(&self, played: &Played) -> Asks {
        read_codex(played)
    }

    fn version(&self) -> &'static str {
        "0.157.0"
    }

    fn expected_capabilities(&self) -> Capabilities {
        codex_capabilities()
    }

    fn stub_var(&self, knob: &str) -> String {
        format!("CODEX_STUB_{knob}")
    }
}

/// What claude-code declares: filesystem fence and `McpPrefixed` run tools.
pub(super) fn claude_capabilities() -> Capabilities {
    Capabilities {
        resume_session: true,
        fence: FenceLevel::Filesystem,
        permission_profiles: true,
        custom_agents: true,
        usage_reporting: true,
        skills: true,
        run_tools: true,
        network_isolation: true,
        tool_naming: ToolNaming::McpPrefixed,
        mid_session_token_cap: true,
    }
}

/// What codex declares: the same set as claude-code, with its run tools
/// named with the server's `-` written `_`, and no mid-session token cap.
fn codex_capabilities() -> Capabilities {
    Capabilities {
        tool_naming: ToolNaming::McpPrefixedUnderscored,
        mid_session_token_cap: false,
        ..claude_capabilities()
    }
}

/// What the mock driver declares by default: tool-call fence exercised via
/// `PolicyBroker`, with `McpPrefixed` naming.
fn mock_capabilities() -> Capabilities {
    Capabilities {
        fence: FenceLevel::ToolCalls,
        ..claude_capabilities()
    }
}

/// Plays one or more turns through the subject's scripted CLI, which streams
/// them from a file and records its argv in another, both reached through the
/// subject's knobs.
pub(super) async fn play_stub(
    subject: &dyn Subject,
    cwd: &Path,
    mut req: SessionOpenRequest,
    prompt_prefix: &str,
    turns: &[Vec<String>],
) -> Vec<Played> {
    let lines_file = cwd.join("contract-lines.jsonl");
    let args_file = cwd.join("contract-args.txt");
    req.env.plain.insert(
        subject.stub_var("LINES_FILE"),
        lines_file.display().to_string(),
    );
    req.env.plain.insert(
        subject.stub_var("ARGS_FILE"),
        args_file.display().to_string(),
    );
    let mut session = subject
        .adapter(ProviderConfig::default())
        .open_session(req, allow_all_broker())
        .await
        .expect("the scripted session opens");
    let mut played = Vec::with_capacity(turns.len());
    for (idx, lines) in turns.iter().enumerate() {
        let borrowed: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_lines(cwd, "contract-lines.jsonl", &borrowed);
        let prompt = if turns.len() == 1 {
            prompt_prefix.to_string()
        } else {
            format!("{prompt_prefix} {}", idx + 1)
        };
        let turn = session
            .send_turn(turn_request(prompt))
            .await
            .expect("the turn starts");
        let events = drain_turn(turn).await;
        let argv: Vec<String> = std::fs::read_to_string(&args_file)
            .expect("the stub records its argv")
            .lines()
            .map(str::to_string)
            .collect();
        played.push(Played {
            events,
            argv,
            cwd: cwd.to_path_buf(),
        });
    }
    played
}

/// A script that completes at once, for a subject asked only for its adapter.
fn idle() -> Script {
    Script {
        model: None,
        steps: Vec::new(),
        outcome: Outcome::Completed("ok".to_string()),
    }
}

/// The SIGINT listener this binary keeps for its whole life.
static INTERRUPT: Mutex<Option<Signal>> = Mutex::new(None);

/// Catches SIGINT in this process before a real CLI is spawned from it.
///
/// A test binary started with SIGINT ignored hands that ignore to every child,
/// and a child cannot trap a signal it inherits as ignored. A caught signal is
/// reset to its default at exec, so the CLI meets SIGINT as it does under the
/// engine. The listener lives in a static, so it outlasts every test.
pub(super) fn catch_interrupt() {
    let mut held = INTERRUPT.lock().unwrap_or_else(PoisonError::into_inner);
    if held.is_none() {
        *held = Some(signal(SignalKind::interrupt()).expect("this process can catch SIGINT"));
    }
}
