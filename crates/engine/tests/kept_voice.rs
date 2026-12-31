//! What agents say survives the daemon. Each test drives a real run whose provider is a puppet:
//! the test says when the agent speaks, uses a tool or falls silent, and then reads the words
//! back the way a client does.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::mpsc;
use yunta_domain::event::{Actor, RunStatus, Surface};
use yunta_domain::id::{RunId, SessionId, Timestamp};
use yunta_domain::session_model::RelayCause;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{RunRequest, RunVoiceParams};
use yunta_protocol::views::{ExpectedRevision, RunView, VoiceMessage, WorkflowPlace};
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    BoxFuture, ModelReport, ProviderError, ProviderRuntime, Session, SessionControl, SessionEnd,
    SessionEvent, SessionFailureCause, SessionSpec, StopReason, ToolDetails, ToolPhase, Turn,
};
use yunta_testkit::agent_double::says_model;
use yunta_testkit::usage::{request_of, turn_of};
use yunta_workspace::git::HermeticGit;

/// Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(30);

const CONFIG: &str = "version: 1
limits:
  tokens_per_session: 500
agent_profiles:
  builder: { provider: claude, model: sonnet }
";

const WORKFLOW: &str = r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  read:
    kind: agent
    prompt: Read the parser.
    outputs:
      note: text
"#;

/// Each reading is one millisecond after the one before, so times tell the order.
fn ticking_clock() -> Clock {
    let ticks = std::sync::atomic::AtomicI64::new(1_750_000_000_000);
    Arc::new(move || {
        Timestamp::from_millis(ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    })
}

fn open_engine(root: &Path) -> Engine {
    Engine::open(
        root.join("repo"),
        root.join("person"),
        root.join("data"),
        Arc::new(InMemoryForge::new()),
        ticking_clock(),
        true,
        yunta_testkit::host::host_paths(root.join("home")),
    )
    .unwrap()
}

struct Puppet {
    events: mpsc::Sender<SessionEvent>,
    turns: mpsc::Receiver<Turn>,
}

struct PuppetProvider(mpsc::UnboundedSender<Puppet>);

impl ProviderRuntime for PuppetProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open(&self, _: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
        let (events_in, events) = mpsc::channel(64);
        let (turns_in, turns) = mpsc::channel(4);
        self.0
            .send(Puppet {
                events: events_in.clone(),
                turns,
            })
            .unwrap();
        Box::pin(async move {
            Ok(Session {
                control: Arc::new(Strings {
                    events: events_in.downgrade(),
                    turns: turns_in,
                }),
                events,
                capabilities: CapabilitySet::default(),
                backend: yunta_domain::launch::SandboxBackend::External,
            })
        })
    }
}

/// An interrupted agent ends its turn, as the CLIs do. The puppet's own sender is the one that
/// keeps the session open.
struct Strings {
    events: mpsc::WeakSender<SessionEvent>,
    turns: mpsc::Sender<Turn>,
}

impl SessionControl for Strings {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.turns.send(turn).await.unwrap();
            Ok(())
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Some(events) = self.events.upgrade() {
                events
                    .send(turn_ended(StopReason::Interrupted))
                    .await
                    .unwrap();
            }
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        None
    }
}

/// A turn that was interrupted ends with no count: what its requests used is all there is.
fn turn_ended(stop_reason: StopReason) -> SessionEvent {
    let is_whole = stop_reason != StopReason::Interrupted;
    SessionEvent::TurnEnded {
        turn_id: "turn-1".to_string(),
        stop_reason,
        usage: is_whole.then(|| turn_of(2)),
        response_text: String::new(),
    }
}

fn says(words: &str) -> SessionEvent {
    SessionEvent::Voice {
        delta: words.to_string(),
    }
}

fn runs_tests(phase: ToolPhase, result: Option<&str>) -> SessionEvent {
    SessionEvent::ToolActivity {
        call_id: "call".to_string(),
        tool: "Bash".to_string(),
        phase,
        details: Box::new(ToolDetails {
            command: Some("cargo test".to_string()),
            result: result.map(str::to_string),
            ..ToolDetails::default()
        }),
    }
}

struct Stage {
    root: TempDir,
    engine: Arc<Engine>,
    drive: tokio::task::JoinHandle<Result<RunView, ProtocolError>>,
    puppet: Puppet,
    live: mpsc::UnboundedReceiver<VoiceMessage>,
    talking: Option<(RunId, SessionId)>,
}

impl Stage {
    async fn set() -> Self {
        let root = TempDir::new().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".yunta")).unwrap();
        std::fs::write(repo.join("lib.rs"), "pub fn parse() {}\n").unwrap();
        std::fs::write(repo.join(".yunta/config.yaml"), CONFIG).unwrap();
        let git =
            HermeticGit::new(root.path().to_path_buf(), &yunta_testkit::host::path_var()).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["add", "."],
            &["commit", "-m", "initial"],
        ] {
            git.run(&repo, args).unwrap();
        }
        let engine = Arc::new(open_engine(root.path()));
        engine
            .workflows()
            .save(
                "read",
                &WorkflowPlace::Project,
                WORKFLOW,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let (opened, mut puppets) = mpsc::unbounded_channel();
        engine.set_provider_factory(Arc::new(move |_| Box::new(PuppetProvider(opened.clone()))));
        let (frames, live) = mpsc::unbounded_channel();
        engine.set_voice_sink(Arc::new(move |frame| {
            // The stage may be gone while the turn still ends.
            let _ = frames.send(frame);
        }));
        let driven = Arc::clone(&engine);
        let mut drive = tokio::spawn(async move {
            driven
                .start_run(
                    &RunRequest {
                        workflow: "read".into(),
                        ..RunRequest::default()
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .await
        });
        let mut puppet = within(async {
            tokio::select! {
                puppet = puppets.recv() => puppet.unwrap(),
                ended = &mut drive => panic!("the run ended before its agent opened: {ended:?}"),
            }
        })
        .await;
        within(puppet.turns.recv()).await.unwrap();
        Self {
            root,
            engine,
            drive,
            puppet,
            live,
            talking: None,
        }
    }

    async fn plays(&mut self, event: SessionEvent) -> VoiceMessage {
        self.puppet.events.send(event).await.unwrap();
        let frame = within(self.live.recv()).await.unwrap();
        self.talking = Some((frame.run_id.clone(), frame.session_id.clone()));
        frame
    }

    /// The agent says nothing for a little over a second, on a clock that jumps to the next thing
    /// due instead of waiting for it.
    async fn falls_silent(&mut self) {
        tokio::time::pause();
        let heard = tokio::time::timeout(Duration::from_millis(1_100), self.live.recv()).await;
        assert!(heard.is_err(), "{heard:?}");
        tokio::time::resume();
    }

    /// The agent ends its turn as if it were done. The engine, which has no note from it, asks
    /// again: the turn is over once it does.
    async fn finishes_its_turn(&mut self) {
        let end = turn_ended(StopReason::EndTurn);
        self.puppet.events.send(end).await.unwrap();
        within(self.puppet.turns.recv()).await.unwrap();
    }

    fn kept(&self, engine: &Engine) -> Vec<VoiceMessage> {
        let (run_id, session_id) = self.talking.clone().unwrap();
        let page = engine
            .run_voice(&RunVoiceParams {
                run_id,
                session_id,
                before: None,
                limit: None,
            })
            .unwrap();
        assert_eq!(page.next_cursor, None);
        page.items
    }

    fn read(&self, engine: &Engine) -> Vec<(String, String)> {
        let kept = self.kept(engine).into_iter();
        kept.map(|m| (m.kind, m.text)).collect()
    }

    /// Each message with the model that came in to write it, if one did.
    fn signed(&self, engine: &Engine) -> Vec<(String, Option<String>)> {
        let kept = self.kept(engine).into_iter();
        kept.map(|m| (m.text, m.stand_in.map(|by| by.model_name)))
            .collect()
    }

    /// Ends the daemon the way a kill does: nothing of the run gets to finish. Then opens
    /// another over the same data.
    async fn killed(&mut self) -> Engine {
        self.drive.abort();
        assert!((&mut self.drive).await.unwrap_err().is_cancelled());
        open_engine(self.root.path())
    }
}

#[track_caller]
fn within<T>(future: impl std::future::Future<Output = T>) -> impl std::future::Future<Output = T> {
    let caller = std::panic::Location::caller();
    async move {
        tokio::time::timeout(PATIENCE, future)
            .await
            .unwrap_or_else(|_| panic!("still waiting at {caller}"))
    }
}

fn kept(kind: &str, text: &str) -> (String, String) {
    (kind.to_string(), text.to_string())
}

/// What the agent said a second ago or earlier is there after a kill in the middle of the turn,
/// and what it says next joins the same message.
///
/// Reached by: `crates/store/src/sqlite.rs`, `crates/store/src/voice.rs`
#[tokio::test]
async fn a_killed_daemon_loses_at_most_the_last_second_an_agent_said() {
    let mut stage = Stage::set().await;
    stage.plays(says("I read the parser. ")).await;
    stage.plays(says("It has no tests.")).await;
    stage.falls_silent().await;
    let said = [kept("voice", "I read the parser. It has no tests.")];
    assert_eq!(stage.read(&stage.engine), said);

    stage.plays(says(" I start with the")).await;
    let restarted = stage.killed().await;
    assert_eq!(stage.read(&restarted), said);
}

/// Two models can write in one session. What each one said is a message of its own, with the name of
/// the one that came in, and is there after a kill.
///
/// Reached by: `crates/engine/src/voice.rs`, `crates/store/src/voice.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn what_each_model_said_is_kept_apart() {
    let mut stage = Stage::set().await;
    stage.plays(says("I read the parser.")).await;
    let moves = says_model(ModelReport {
        because: Some(RelayCause::Flagged),
        ..ModelReport::of("claude-opus-4-8")
    });
    stage.puppet.events.send(moves).await.unwrap();
    let live = stage.plays(says("It has no tests.")).await;
    assert_eq!(live.stand_in.unwrap().model_name, "Opus 4.8");
    stage.falls_silent().await;
    let said = [
        ("I read the parser.".to_string(), None),
        ("It has no tests.".to_string(), Some("Opus 4.8".to_string())),
    ];
    assert_eq!(stage.signed(&stage.engine), said);

    let restarted = stage.killed().await;
    assert_eq!(stage.signed(&restarted), said);
}

/// A client that opens an agent in the middle of a sentence was not listening to the start of
/// it, so what it reads holds every word up to there and not only the ones written by then.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_word_can_be_read_as_soon_as_it_is_told() {
    let stage = Stage::set().await;
    let (reads, mut read) = mpsc::unbounded_channel();
    let reader = Arc::downgrade(&stage.engine);
    stage.engine.set_voice_sink(Arc::new(move |frame| {
        let asked = RunVoiceParams {
            run_id: frame.run_id,
            session_id: frame.session_id,
            before: None,
            limit: None,
        };
        let page = reader.upgrade().unwrap().run_voice(&asked).unwrap();
        let said: String = page.items.into_iter().map(|row| row.text).collect();
        // The stage may be gone while the turn still ends.
        let _ = reads.send(said);
    }));
    for (says_now, said) in [
        ("I read ", "I read "),
        ("the parser.", "I read the parser."),
    ] {
        stage.puppet.events.send(says(says_now)).await.unwrap();
        assert_eq!(within(read.recv()).await.unwrap(), said);
    }
}

/// Words spoken while a tool runs wait their second, and the end of the tool writes them with
/// it: its result is never on record while something the agent said before it is missing.
///
/// Reached by: `crates/store/src/voice.rs`, `crates/engine/src/exec_loop/tool_calls.rs`
#[tokio::test]
async fn a_tool_call_that_ends_takes_the_words_spoken_meanwhile_with_it() {
    let mut stage = Stage::set().await;
    stage.plays(says("I run the tests.")).await;
    let started = stage.plays(runs_tests(ToolPhase::Started, None)).await;
    stage.plays(says("While they run, ")).await;
    stage.plays(says("I read the docs.")).await;
    let ended = stage
        .plays(runs_tests(
            ToolPhase::Finished { is_error: false },
            Some("3 passed"),
        ))
        .await;

    let restarted = stage.killed().await;
    assert_eq!(
        stage.read(&restarted),
        [
            kept("voice", "I run the tests."),
            kept("tool_finished", &ended.text),
            kept("voice", "While they run, I read the docs."),
        ]
    );
    let (run_id, session_id) = stage.talking.clone().unwrap();
    let page = restarted
        .run_voice(&RunVoiceParams {
            run_id,
            session_id,
            before: None,
            limit: None,
        })
        .unwrap();
    let call = page.items.iter().find(|m| m.tool_call.is_some()).unwrap();
    assert_eq!((call.at, call.seq), (started.at, ended.seq));
    assert_eq!(
        call.tool_call.as_ref().unwrap().result.as_deref(),
        Some("3 passed")
    );
}

/// However a turn ends, its last words are kept: they do not wait for a second that never comes.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn the_last_words_of_a_turn_are_kept_however_it_ends() {
    for ending in ["done", "stopped", "capped", "lost", "shut down"] {
        let mut stage = Stage::set().await;
        stage.plays(says("I was about to ")).await;
        let (run_id, _) = stage.talking.clone().unwrap();
        match ending {
            "done" => stage.finishes_its_turn().await,
            "stopped" => {
                let actor = Actor::person("alice", Surface::Cli);
                let run = within(stage.engine.stop_run(&run_id, actor)).await.unwrap();
                assert_eq!(run.status, RunStatus::Stopped);
            }
            "capped" => {
                let spent = SessionEvent::Usage(request_of(600));
                stage.puppet.events.send(spent).await.unwrap();
            }
            "lost" => {
                let died = SessionEvent::Ended(SessionEnd::Failed(SessionFailureCause::Died {
                    exit_code: Some(137),
                    stderr_tail: String::new(),
                }));
                stage.puppet.events.send(died).await.unwrap();
            }
            _ => within(stage.engine.let_go_of_the_runs()).await,
        }
        if ending != "done" {
            within(&mut stage.drive).await.unwrap().unwrap();
        }
        let reopened = open_engine(stage.root.path());
        assert_eq!(
            stage.read(&reopened),
            [kept("voice", "I was about to ")],
            "a turn that was {ending}"
        );
    }
}

/// Reached by: `crates/store/src/voice.rs`
#[tokio::test]
async fn a_long_answer_reads_as_one_message_and_pages_from_the_end() {
    let mut stage = Stage::set().await;
    let paragraph = "The parser reads one line at a time. ".repeat(64);
    let mut answer = String::new();
    for _ in 0..12 {
        stage.plays(says(&paragraph)).await;
        answer.push_str(&paragraph);
    }
    let first = stage.plays(runs_tests(ToolPhase::Started, None)).await;
    stage.plays(says("Waiting.")).await;
    stage.finishes_its_turn().await;

    let whole = stage.read(&stage.engine);
    assert_eq!(whole.len(), 3, "{whole:?}");
    assert_eq!(whole.first(), Some(&kept("voice", &answer)));

    let mut paged = Vec::new();
    let mut before = None;
    loop {
        let page = stage
            .engine
            .run_voice(&RunVoiceParams {
                run_id: first.run_id.clone(),
                session_id: first.session_id.clone(),
                before,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(page.items.len(), 1);
        paged.extend(page.items.into_iter().map(|m| (m.kind, m.text)));
        before = page.next_cursor;
        if before.is_none() {
            break;
        }
    }
    paged.reverse();
    assert_eq!(paged, whole);
}
