//! Agents that follow a script. A test says what the agent of each step does in each of its
//! turns, as a list of [`Act`]s, and may hold one of them in the middle of a command to look at
//! the run while it works.
//!
//! An agent here does everything a real one does that a run hears of: it talks, runs commands,
//! edits the worktree, and calls the tools of the run through the session's own socket. Only the
//! CLI is missing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch, Notify};
use yunta_domain::id::Timestamp;
use yunta_domain::launch::SandboxBackend;
use yunta_domain::spend::TokenTotals;
use yunta_protocol::views::VoiceMessage;
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    BoxFuture, ModelReport, ModelUsage, ProviderError, ProviderRuntime, Session, SessionControl,
    SessionEnd, SessionEvent, SessionFailureCause, SessionSpec, StopReason, ToolDetails, ToolPhase,
    Turn, TurnUsage,
};
use yunta_sandbox::confinement::{wrap_command, Confinement};
use yunta_sandbox::process::{ConfinedChild, ProcessMark};
use yunta_testkit::agent_double::says_model;

/// What every turn of an agent uses, by the model that answers.
const TURN_USED: TokenTotals = TokenTotals {
    uncached_input: 3_200,
    cache_write: 0,
    cache_write_1h: 0,
    cache_read: 21_000,
    output: 700,
};

pub enum Act {
    Says(String),
    Runs {
        command: String,
        seconds: i64,
        prints: String,
    },
    /// Starts a command and stays in it until the test lets go of this name.
    StaysIn(&'static str, String),
    /// Tells the others by this name that it is there.
    Arrives(&'static str),
    /// Does nothing until an agent is there by this name: two that work at once share one clock, so
    /// without an order when each of them starts and ends is up to the machine.
    WaitsFor(&'static str),
    /// Leaves this text in a file of the worktree, or takes the file away.
    Writes(&'static str, Option<String>),
    Calls(&'static str, Value),
    /// Asks to edit a file out of its reach, for this reason. When a person has to answer, the
    /// turn ends there.
    NeedsFile(&'static str, &'static str),
    /// The same for two files, in two calls that go out at once.
    NeedsBoth([&'static str; 2], &'static str),
    /// Calls a tool that refuses the call, and says this among the rest.
    IsRefused(&'static str, Value, &'static str),
    /// Runs a command in the box of its session, which lets it through or does not.
    InTheBox {
        command: &'static str,
        is_let: bool,
    },
    /// The CLI says that this model answers from here on, its own or one in its place.
    AnswersAs(&'static str),
    Fails(SessionFailureCause),
}

pub fn says(words: &str) -> Act {
    Act::Says(words.to_owned())
}

pub fn runs(command: &str, seconds: i64, prints: &str) -> Act {
    Act::Runs {
        command: command.to_owned(),
        seconds,
        prints: prints.to_owned(),
    }
}

pub fn stays_in(name: &'static str, command: &str) -> Act {
    Act::StaysIn(name, command.to_owned())
}

pub fn writes(path: &'static str, text: &str) -> Act {
    Act::Writes(path, Some(text.to_owned()))
}

pub fn submits(output: &str, value: Value) -> Act {
    Act::Calls("submit", json!({ "output": output, "value": value }))
}

pub fn answers_notes(scene: &Scene<'_>, answer: &str) -> Vec<Act> {
    let notes = scene.prompt.split_once("### Carried Person Notes");
    let lines = notes.map_or("", |(_, carried)| carried).lines();
    lines
        .filter_map(|line| line.trim().strip_prefix("- Note #")?.split_once(' '))
        .filter_map(|(number, _)| number.parse::<usize>().ok())
        .map(|note| {
            let answered = json!({ "note": note, "answer": answer, "followed": true });
            Act::Calls("answer_note", answered)
        })
        .collect()
}

pub struct Scene<'a> {
    /// Everything the agent was told, from the first turn of its session to this one.
    pub prompt: &'a str,
    pub model: &'a str,
}

impl Scene<'_> {
    pub fn is_told(&self, words: &str) -> bool {
        self.prompt.contains(words)
    }
}

pub type Script = fn(&Scene<'_>) -> Vec<Act>;

/// The clock of a project: it moves when something in the script takes time, so the same run
/// always takes the same time.
#[derive(Clone)]
pub struct Hands(Arc<AtomicI64>);

impl Hands {
    /// A morning of work.
    const START: i64 = 1_786_096_800_000;

    pub fn new() -> Self {
        Self(Arc::new(AtomicI64::new(Self::START)))
    }

    pub fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0.load(Ordering::SeqCst))
    }

    pub fn pass(&self, seconds: i64) {
        self.0.fetch_add(seconds * 1_000, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Held {
    names: BTreeSet<&'static str>,
    there: BTreeSet<&'static str>,
    refuses_interrupts: bool,
}

#[derive(Clone)]
pub struct Cast {
    script: Script,
    hands: Hands,
    held: Arc<watch::Sender<Held>>,
    /// The commands that hold an agent, by what they run, until the engine hears of them.
    stays: Arc<Mutex<BTreeMap<String, &'static str>>>,
    /// The turns of every agent, as each one was told.
    told: Arc<Mutex<Vec<String>>>,
}

impl Cast {
    pub fn new(script: Script, hands: Hands) -> Self {
        Self {
            script,
            hands,
            held: Arc::new(watch::Sender::new(Held::default())),
            stays: Arc::default(),
            told: Arc::default(),
        }
    }

    /// Holds the next agent that comes to `name`, whoever was there before.
    pub fn hold(&self, name: &'static str) {
        self.held.send_modify(|held| {
            held.names.insert(name);
            held.there.remove(name);
        });
    }

    pub fn let_go(&self, name: &'static str) {
        self.held.send_modify(|held| {
            held.names.remove(name);
        });
    }

    pub fn refuse_interrupts(&self) {
        self.held.send_modify(|held| held.refuses_interrupts = true);
    }

    /// Waits until the agent is held at `name`, with everything it did before on record.
    pub async fn is_there(&self, name: &'static str) {
        let mut held = self.held.subscribe();
        held.wait_for(|held| held.there.contains(name))
            .await
            .unwrap();
    }

    /// What each turn that says `words` told its agent, in the order they came.
    pub fn told(&self, words: &str) -> Vec<String> {
        let turns = self.told.lock().unwrap();
        let said = turns.iter().filter(|turn| turn.contains(words));
        said.cloned().collect()
    }

    /// Hears what the engine heard. The engine writes a command down right after it says that it
    /// started, in the same step of the same thread.
    pub fn hears(&self, frame: &VoiceMessage) {
        let command = frame
            .tool_call
            .as_ref()
            .and_then(|call| call.command.as_ref());
        let name = command.and_then(|command| self.stays.lock().unwrap().remove(command));
        if let Some(name) = name {
            self.arrives(name);
        }
    }

    fn arrives(&self, name: &'static str) {
        self.held.send_modify(|held| {
            held.there.insert(name);
        });
    }

    async fn plays(&self, stage: &Stage, acts: Vec<Act>) -> Result<(), SessionFailureCause> {
        for act in acts {
            match act {
                Act::Says(words) => {
                    self.hands.pass(4);
                    stage.shows(SessionEvent::Voice { delta: words }).await;
                }
                Act::Runs {
                    command,
                    seconds,
                    prints,
                } => {
                    let call = stage.starts(&command).await;
                    self.hands.pass(seconds);
                    stage.ends(call, &command, &prints).await;
                }
                Act::StaysIn(name, command) => {
                    self.stays.lock().unwrap().insert(command.clone(), name);
                    let call = stage.starts(&command).await;
                    self.hands.pass(3);
                    let mut held = self.held.subscribe();
                    held.wait_for(|held| !held.names.contains(name))
                        .await
                        .unwrap();
                    stage.ends(call, &command, "").await;
                }
                Act::Arrives(name) => self.arrives(name),
                Act::WaitsFor(name) => self.is_there(name).await,
                Act::Writes(path, text) => {
                    self.hands.pass(6);
                    let file = stage.tree.join(path);
                    match text {
                        Some(text) => {
                            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                            std::fs::write(file, text).unwrap();
                        }
                        None => std::fs::remove_file(file).unwrap(),
                    }
                }
                Act::Calls(tool, arguments) => {
                    self.hands.pass(2);
                    stage.calls(tool, arguments).await;
                }
                Act::NeedsFile(path, reason) => {
                    self.hands.pass(2);
                    if stage.needs(path, reason).await {
                        return Ok(());
                    }
                }
                Act::NeedsBoth([one, other], reason) => {
                    self.hands.pass(2);
                    let waits = tokio::join!(stage.needs(one, reason), stage.needs(other, reason));
                    if waits.0 || waits.1 {
                        return Ok(());
                    }
                }
                Act::IsRefused(tool, arguments, says) => {
                    self.hands.pass(2);
                    let said = stage.asks(tool, arguments).await.unwrap_err().to_string();
                    assert!(said.contains(says), "`{tool}` said {said}");
                }
                Act::InTheBox { command, is_let } => {
                    self.hands.pass(2);
                    assert_eq!(stage.runs_in_the_box(command).await, is_let, "{command}");
                }
                Act::AnswersAs(model) => stage.shows(says_model(ModelReport::of(model))).await,
                Act::Fails(cause) => return Err(cause),
            }
        }
        Ok(())
    }
}

struct Stage {
    events: mpsc::Sender<SessionEvent>,
    tree: PathBuf,
    confinement: Confinement,
    mark: ProcessMark,
    socket: Option<PathBuf>,
    calls: AtomicI64,
}

impl Stage {
    async fn shows(&self, event: SessionEvent) {
        // The engine may have closed the session meanwhile.
        let _ = self.events.send(event).await;
    }

    /// A refusal is the script's mistake, so it stops the test with what the tool said.
    async fn calls(&self, tool: &str, arguments: Value) -> Value {
        let answer = self.asks(tool, arguments.clone()).await;
        answer.unwrap_or_else(|refused| panic!("`{tool}` refused {arguments}: {refused}"))
    }

    async fn asks(&self, tool: &str, arguments: Value) -> Result<Value, Value> {
        let socket = self.socket.as_deref().expect("a session has its tools");
        calls(socket, tool, arguments).await
    }

    /// Asks for a file out of its reach, and says whether a person answers first.
    async fn needs(&self, path: &str, reason: &str) -> bool {
        let asks = json!({ "files": [path], "why": reason });
        let answer = self.calls("go_outside_plan", asks).await;
        answer["structuredContent"]["result"]["waiting"].is_string()
    }

    async fn runs_in_the_box(&self, command: &str) -> bool {
        let command = ["-c".to_owned(), command.to_owned()];
        let boxed = wrap_command(&self.confinement, Path::new("/bin/sh"), &command).unwrap();
        let mut runs = ConfinedChild::spawn(boxed, self.mark.clone()).unwrap();
        runs.wait_command_status().await.unwrap().success()
    }

    async fn starts(&self, command: &str) -> i64 {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.shows(command_event(call, command, ToolPhase::Started, None))
            .await;
        call
    }

    async fn ends(&self, call: i64, command: &str, prints: &str) {
        let ended = ToolPhase::Finished { is_error: false };
        self.shows(command_event(call, command, ended, Some(prints)))
            .await;
    }
}

fn command_event(call: i64, command: &str, phase: ToolPhase, prints: Option<&str>) -> SessionEvent {
    SessionEvent::ToolActivity {
        call_id: format!("call-{call}"),
        tool: "Bash".to_owned(),
        details: Box::new(ToolDetails {
            command: Some(command.to_owned()),
            result: prints.map(str::to_owned),
            exit_code: prints.map(|_| 0),
            ..ToolDetails::default()
        }),
        phase,
    }
}

/// What the tool says, or what it says to refuse the call.
async fn calls(socket: &Path, tool: &str, arguments: Value) -> Result<Value, Value> {
    let (reads, mut writes) = UnixStream::connect(socket).await.unwrap().into_split();
    let mut lines = BufReader::new(reads).lines();
    let opens = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "cast", "version": "1"},
    }});
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
        "name": tool, "arguments": arguments,
    }});
    let sent = format!("{opens}\n{ready}\n{call}\n");
    writes.write_all(sent.as_bytes()).await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let mut reply: Value = serde_json::from_str(&line).unwrap();
        if reply["id"] == 2 {
            let refused = reply["result"]["isError"] == true || !reply["error"].is_null();
            return if refused {
                Err(reply)
            } else {
                Ok(reply["result"].take())
            };
        }
    }
    panic!("the run closed `{tool}` without an answer");
}

pub struct Actor(pub Cast);

impl ProviderRuntime for Actor {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
        let (events_in, events) = mpsc::channel(64);
        let (turns_in, turns) = mpsc::channel(4);
        let interrupted = Arc::new(Notify::new());
        let model = spec.model.clone().unwrap_or_default();
        tokio::spawn(acts(
            self.0.clone(),
            spec,
            events_in,
            turns,
            Arc::clone(&interrupted),
        ));
        let mut held = self.0.held.subscribe();
        Box::pin(async move {
            // A CLI that is slow to start, for a test that holds its model.
            held.wait_for(|held| !held.names.contains(model.as_str()))
                .await
                .unwrap();
            Ok(Session {
                control: Arc::new(Strings {
                    turns: turns_in,
                    interrupted: (!held.borrow().refuses_interrupts).then_some(interrupted),
                }),
                events,
                capabilities: CapabilitySet::default(),
                backend: SandboxBackend::External,
            })
        })
    }
}

async fn acts(
    cast: Cast,
    spec: SessionSpec,
    events: mpsc::Sender<SessionEvent>,
    mut turns: mpsc::Receiver<Turn>,
    interrupted: Arc<Notify>,
) {
    let mut prompt = spec.system_prompt.clone().unwrap_or_default();
    let stage = Stage {
        events,
        tree: spec.tree.clone(),
        confinement: spec.launch.confinement.clone(),
        mark: spec.process_mark.clone(),
        socket: spec.mcp_socket.clone(),
        calls: AtomicI64::new(0),
    };
    while let Some(turn) = turns.recv().await {
        prompt.push('\n');
        prompt.push_str(&turn.prompt);
        cast.told.lock().unwrap().push(turn.prompt.clone());
        let script = (cast.script)(&Scene {
            prompt: &prompt,
            model: spec.model.as_deref().unwrap_or_default(),
        });
        let stop_reason = tokio::select! {
            biased;
            () = interrupted.notified() => StopReason::Interrupted,
            played = cast.plays(&stage, script) => match played {
                Ok(()) => StopReason::EndTurn,
                Err(cause) => {
                    stage.shows(SessionEvent::Ended(SessionEnd::Failed(cause))).await;
                    return;
                }
            },
        };
        stage
            .shows(SessionEvent::TurnEnded {
                turn_id: turn.id,
                stop_reason,
                usage: Some(TurnUsage {
                    models: vec![ModelUsage {
                        tokens: TURN_USED,
                        ..ModelUsage::default()
                    }],
                    ..TurnUsage::default()
                }),
                response_text: String::new(),
            })
            .await;
    }
    stage.shows(SessionEvent::Ended(SessionEnd::Clean)).await;
}

struct Strings {
    turns: mpsc::Sender<Turn>,
    interrupted: Option<Arc<Notify>>,
}

impl SessionControl for Strings {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            let sent = self.turns.send(turn).await;
            sent.map_err(|gone| ProviderError::Protocol(gone.to_string()))
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            let Some(interrupted) = &self.interrupted else {
                return Err(ProviderError::Protocol("cannot interrupt".into()));
            };
            interrupted.notify_one();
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
