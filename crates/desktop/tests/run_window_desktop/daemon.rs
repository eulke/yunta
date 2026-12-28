//! A daemon that serves one run at one moment, as the script of a run's window says a driver keeps
//! it: it answers every read by itself and holds what a person does for the test to answer.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot, Notify};
use yunta_desktop::connection::EpochNotification;
use yunta_desktop::{DaemonOption, DesktopTransport};
use yunta_domain::config::ConfigScope;
use yunta_domain::id::SessionId;
use yunta_domain::settings::{form, ConfigEdit, ConfigForm};
use yunta_domain::workspaces::{Access, Workspace, WorkspaceListResult};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{ConfigEditParams, Method, Role, RunPreflightParams};
use yunta_protocol::side_chat::SideChat;
use yunta_protocol::thread::{RunThread, TaskState};
use yunta_protocol::usage::ProviderPricesView;
use yunta_protocol::views::{
    DaemonStatusView, MigrationPlanView, Page, RunChange, RunView, SubscriptionEvent, VoiceMessage,
};
use yunta_testkit::new_run::{NewRunScript, Verdict};
use yunta_testkit::run_window::{Moment, RunWindowScript, SentWords};

/// The daemon of the desk. It is a remote one, so a run has an address a person can copy.
pub const HOME: &str = "remote:https://yunta.example";

pub const WORKSPACE: &str = "payments";

/// The line of `src/retry.rs` the script quotes, and what it says at both sides of the change.
pub const QUOTED_LINE: u32 = 8;
const QUOTED_CODE: &str = "    .min(MAX_RETRY_DELAY_MS)";

type Answered = Result<Value, ProtocolError>;

/// A request the window sent.
#[derive(Debug, Clone)]
pub struct Sent {
    pub method: Method,
    pub params: Value,
}

/// The same request, until something answers it.
struct Waits {
    sent: Sent,
    answer: oneshot::Sender<Answered>,
}

/// What the daemon keeps, and what the window asked of it.
pub struct Served {
    pub at: Moment,
    /// What the window sent to an agent.
    pub words: SentWords,
    chat: SideChat,
    /// The page of the script each session answers with.
    pub voices: BTreeMap<SessionId, String>,
    /// What one session said, when no page of the script does.
    pub said: Option<(SessionId, Page<VoiceMessage>)>,
    /// The session at work on the first task of the plan. Nobody is at the tasks without it.
    pub at_the_task: Option<SessionId>,
    pub receipt: Value,
    pub prices: ProviderPricesView,
    /// Every read waits for [`ScriptDaemon::answer_reads`].
    pub holds: bool,
    held: Vec<Waits>,
    /// The methods of the reads that came while they wait.
    pub reads: Vec<String>,
    /// What a person did that no step took yet, oldest first.
    pub sent: VecDeque<Sent>,
    unanswered: Vec<Waits>,
    pub opened: Vec<String>,
    /// The sessions whose reads count: the row of an agent at work opens by itself, and reads
    /// what no step asked for.
    pub counted: BTreeSet<SessionId>,
    /// The first read of the side chat, until the test says what is in it or goes on.
    chat_opens: Option<oneshot::Sender<Answered>>,
    chat_wait: Option<oneshot::Sender<Answered>>,
    /// The first `run.get` after a drop comes before the window says it is back.
    comes_back: bool,
    /// The `run.get` the app sends before it hands over a push that skipped revisions.
    fills_a_gap: bool,
    pushed: Option<u64>,
    pub maintenance: Option<String>,
    /// Whether the app that looks for the daemon finds it.
    pub is_there: bool,
}

pub struct ScriptDaemon {
    script: RunWindowScript,
    new_run: NewRunScript,
    role: Role,
    served: Mutex<Served>,
    pushes: broadcast::Sender<EpochNotification>,
    losses: broadcast::Sender<u64>,
    /// Counts each request taken and each answer given, so a settle knows when the window and the
    /// daemon are both done.
    pub progress: AtomicUsize,
    pub notify: Arc<Notify>,
}

pub fn daemon_option(id: &str) -> DaemonOption {
    DaemonOption {
        id: id.to_string(),
        label: id.to_string(),
        is_remote: true,
        is_preview: false,
    }
}

pub fn refusal(code: ErrorCode, fix: &str) -> ProtocolError {
    ProtocolError::new(code, None, fix)
}

/// Whether the daemon answers a request by itself, from the moment the run is at.
fn is_a_read(sent: &Sent) -> bool {
    let has = |name: &str| match &sent.params[name] {
        Value::Null => false,
        Value::Array(list) => !list.is_empty(),
        _ => true,
    };
    match sent.method {
        Method::RunGet
        | Method::RunThread
        | Method::RunVoice
        | Method::ProviderModels
        | Method::ProviderQuotas
        | Method::ProviderStatus => true,
        Method::DecisionGet => !has("text") && !has("notes"),
        Method::SideChatGet => !has("after"),
        _ => false,
    }
}

/// Whether a request is one of the window's, which a step answers.
fn is_an_act(method: Method) -> bool {
    matches!(
        method,
        Method::DecisionGet
            | Method::DecisionNote
            | Method::DecisionResolve
            | Method::SessionSteer
            | Method::SessionInterrupt
            | Method::RunStop
            | Method::RunClose
            | Method::RunResume
            | Method::RunSync
            | Method::RunDelete
            | Method::RunGrant
            | Method::RunGrantPreview
            | Method::RunStart
            | Method::SideChatAsk
            | Method::SideChatStop
    )
}

fn is_of_the_chat(waits: &Waits) -> bool {
    waits.sent.method.name().starts_with("side_chat.")
}

impl ScriptDaemon {
    pub fn new(script: RunWindowScript, moment: &str, role: Role) -> Result<Self, String> {
        let new_run = NewRunScript::load().map_err(|error| error.to_string())?;
        let served = Served {
            at: script.moment(moment)?,
            words: SentWords::default(),
            chat: script.chat("empty")?,
            voices: BTreeMap::new(),
            said: None,
            at_the_task: None,
            receipt: Value::Null,
            prices: ProviderPricesView::default(),
            holds: false,
            held: Vec::new(),
            reads: Vec::new(),
            sent: VecDeque::new(),
            unanswered: Vec::new(),
            opened: Vec::new(),
            counted: BTreeSet::new(),
            chat_opens: None,
            chat_wait: None,
            comes_back: false,
            fills_a_gap: false,
            pushed: None,
            maintenance: None,
            is_there: true,
        };
        Ok(Self {
            script,
            new_run,
            role,
            served: Mutex::new(served),
            pushes: broadcast::channel(64).0,
            losses: broadcast::channel(4).0,
            progress: AtomicUsize::new(0),
            notify: Arc::new(Notify::new()),
        })
    }

    pub fn served(&self) -> MutexGuard<'_, Served> {
        self.served.lock().expect("no holder of the daemon panics")
    }

    pub const fn script(&self) -> &RunWindowScript {
        &self.script
    }

    /// The daemon says who may answer each decision, for whoever asked.
    fn run_as_served(&self, run: &RunView) -> RunView {
        let mut run = run.clone();
        let may = matches!(self.role, Role::Admin | Role::Approver);
        for decision in &mut run.decisions {
            decision.can_resolve = Some(may);
        }
        run
    }

    fn moved_on(&self) {
        self.progress.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    // What a step says of the daemon.

    /// Takes the oldest request without an answer that `is` one.
    fn next(&self, is: impl Fn(Method) -> bool) -> Result<Waits, String> {
        let mut served = self.served();
        let at = served
            .unanswered
            .iter()
            .position(|waits| is(waits.sent.method));
        let at = at.ok_or("no request waits for it")?;
        Ok(served.unanswered.remove(at))
    }

    /// Lets go of the requests of `method` at the front that are `on_the_way` to what the person is
    /// after, as every letter of an amount asks about what is written so far.
    pub fn lets_go(&self, method: Method, on_the_way: impl Fn(&Value) -> bool) {
        let served = &mut *self.served();
        while let Some(sent) = served.sent.front() {
            if sent.method != method || !on_the_way(&sent.params) {
                break;
            }
            let is_it =
                |waits: &Waits| waits.sent.method == method && waits.sent.params == sent.params;
            if let Some(at) = served.unanswered.iter().rposition(is_it) {
                served.unanswered.remove(at);
            }
            served.sent.pop_front();
        }
    }

    /// Answers the oldest request of one of `methods`, with what `answer` makes of its params.
    pub fn answer(
        &self,
        methods: &[Method],
        answer: impl FnOnce(&Value) -> Result<Value, String>,
    ) -> Result<(), String> {
        let waits = self.next(|method| methods.contains(&method))?;
        let answer = answer(&waits.sent.params)?;
        tell(waits.answer, Ok(answer));
        Ok(())
    }

    /// Refuses the oldest request that is not of the side chat.
    pub fn refuse(&self, error: ProtocolError) -> Result<(), String> {
        let waits = self.next(|method| !method.name().starts_with("side_chat."))?;
        tell(waits.answer, Err(error));
        Ok(())
    }

    pub fn refuse_the_question(&self, error: ProtocolError) -> Result<(), String> {
        let waits = self.next(|method| method == Method::SideChatAsk)?;
        tell(waits.answer, Err(error));
        Ok(())
    }

    /// The run is at `moment`, and is what every answer from here on says.
    pub fn goes_to(&self, moment: &str) -> Result<Value, String> {
        let at = self.script.moment(moment)?;
        let run = json!(self.run_as_served(&at.run));
        self.served().at = at;
        Ok(run)
    }

    pub fn answer_reads(&self) {
        let held = std::mem::take(&mut self.served().held);
        for waits in held {
            let answer = self.read(&waits.sent);
            tell(waits.answer, answer);
        }
    }

    pub fn fail_reads(&self, fix: &str) {
        let held = std::mem::take(&mut self.served().held);
        for waits in held {
            tell(waits.answer, Err(refusal(ErrorCode::Unavailable, fix)));
        }
    }

    /// The connection is lost, and whatever was on its way with it.
    pub fn drops(&self) {
        let mut served = self.served();
        let mut lost = std::mem::take(&mut served.unanswered);
        lost.append(&mut served.held);
        let mut lost: Vec<_> = lost.into_iter().map(|waits| waits.answer).collect();
        lost.extend(served.chat_wait.take());
        lost.extend(served.chat_opens.take());
        served.comes_back = false;
        drop(served);
        for answer in lost {
            tell(
                answer,
                Err(refusal(ErrorCode::Unavailable, "The connection dropped.")),
            );
        }
    }

    /// The daemon goes away without a word, until `is_there` says it is back.
    pub fn goes_away(&self) {
        self.served().is_there = false;
        // best-effort: the app hears it while it is open.
        let _ = self.losses.send(self.current_generation());
    }

    pub fn returns(&self) {
        self.served().comes_back = true;
    }

    /// Whether the side chat waits for more to be said. A read the window let go waits no more.
    pub fn chat_waits(&self) -> bool {
        let served = self.served();
        served
            .chat_wait
            .as_ref()
            .is_some_and(|wait| !wait.is_closed())
    }

    /// The side chat opens with what is in it.
    pub fn chat_is_read(&self) {
        let opens = self.served().chat_opens.take();
        if let Some(opens) = opens {
            let chat = json!(self.served().chat);
            tell(opens, Ok(chat));
        }
    }

    /// The side chat says `chat`, to each request about it that has no answer, and whether there was
    /// one: a window that asked for nothing hears nothing.
    pub fn chat_is(&self, chat: &str) -> Result<bool, String> {
        let chat = self.script.chat(chat)?;
        let mut served = self.served();
        served.chat = chat.clone();
        let (mut asked, unanswered): (Vec<_>, Vec<_>) = std::mem::take(&mut served.unanswered)
            .into_iter()
            .partition(is_of_the_chat);
        served.unanswered = unanswered;
        let (held, others): (Vec<_>, Vec<_>) = std::mem::take(&mut served.held)
            .into_iter()
            .partition(is_of_the_chat);
        served.held = others;
        asked.extend(held);
        let mut answers: Vec<_> = asked.into_iter().map(|waits| waits.answer).collect();
        let wait = served.chat_wait.take().filter(|wait| !wait.is_closed());
        if answers.is_empty() {
            answers.extend(wait);
        }
        answers.extend(served.chat_opens.take());
        drop(served);
        let is_heard = !answers.is_empty();
        for answer in answers {
            tell(answer, Ok(json!(chat)));
        }
        Ok(is_heard)
    }

    /// The run goes to `moment`, so the questions its side chat suggests are other ones. Gives the
    /// one it was at.
    pub fn moves_to(&self, moment: &str) -> Result<String, String> {
        let (run, before) = {
            let at = &mut self.served().at;
            at.run.revision += 1;
            at.thread.revision += 1;
            let before = std::mem::replace(&mut at.thread.moment, moment.to_owned());
            (at.run.clone(), before)
        };
        self.push_run(&run)?;
        Ok(before)
    }

    // What the daemon says by itself.

    fn push(&self, event: SubscriptionEvent) -> Result<(), String> {
        let pushed = self.pushes.send(EpochNotification {
            generation: 0,
            notification: event.into_notification(),
        });
        pushed
            .map(drop)
            .map_err(|_| "nobody listens to the daemon".to_string())
    }

    /// Says how the run is, whether or not it is where the run is by now.
    pub fn push_run(&self, run: &RunView) -> Result<(), String> {
        {
            let mut served = self.served();
            let before = served.pushed.replace(run.revision);
            served.fills_a_gap = before.is_some_and(|before| run.revision > before + 1);
        }
        self.push(SubscriptionEvent::RunChanged {
            topic: format!("run:{}", run.id),
            change: Box::new(RunChange {
                run_id: run.id.clone(),
                revision: run.revision,
                snapshot: self.run_as_served(run),
            }),
        })
    }

    /// Says that the run was deleted, though it goes on answering about it.
    pub fn push_deletion(&self) -> Result<(), String> {
        let run_id = self.served().at.run.id.clone();
        self.push(SubscriptionEvent::RunDeleted {
            topic: "runs".to_string(),
            run_id,
            project_id: None,
        })
    }

    pub fn push_voice(&self, message: VoiceMessage) -> Result<(), String> {
        let run_id = self.served().at.run.id.clone();
        self.push(SubscriptionEvent::RunVoice {
            topic: format!("run:{run_id}/voice"),
            run_id,
            message,
        })
    }

    pub fn push_lag(&self) -> Result<(), String> {
        let topic = format!("run:{}/voice", self.served().at.run.id);
        self.push(SubscriptionEvent::ResyncRequired {
            topic,
            reason: "lagged".to_string(),
        })
    }

    // What it answers by itself.

    fn read(&self, sent: &Sent) -> Answered {
        let served = self.served();
        let params = &sent.params;
        match sent.method {
            Method::RunGet => {
                let mut run = self.run_as_served(&served.at.run);
                if let Ok(asked) = serde_json::from_value(params["run_id"].clone()) {
                    run.id = asked;
                }
                Ok(json!(run))
            }
            Method::RunThread => {
                let thread = served.words.thread(&served.at);
                let mut thread = thread_with_parts(thread, served.at_the_task.as_ref());
                thread["run"] = params["run_id"].clone();
                Ok(thread)
            }
            Method::DecisionGet => {
                let asked = params["decision_id"].as_str().unwrap_or_default();
                let mut held = served.at.decisions.iter();
                let view = held.find(|view| view.id.as_str() == asked);
                let closed = || refusal(ErrorCode::NotFound, "It is closed.");
                view.map(|view| json!(view)).ok_or_else(closed)
            }
            Method::RunVoice => {
                let session = params["session_id"].as_str().unwrap_or_default();
                let said = served.said.as_ref();
                if let Some((_, page)) = said.filter(|(said, _)| said.as_str() == session) {
                    return Ok(json!(page));
                }
                let mut kept = served.voices.iter();
                let kept = kept.find(|(held, _)| held.as_str() == session);
                let kept = kept.map(|(_, page)| page.as_str());
                let page = params["before"].as_str().or(kept).unwrap_or("nothing");
                let page = self.script.voice(page);
                let page = page.map_err(|why| refusal(ErrorCode::NotFound, &why))?;
                Ok(json!(page))
            }
            Method::SideChatGet => Ok(json!(served.chat)),
            Method::ProviderModels => Ok(json!(served.at.models)),
            Method::ProviderQuotas => Ok(json!(self.script.quotas)),
            // None of them says that it does not start.
            Method::ProviderStatus => Ok(json!([])),
            other => Err(refusal(ErrorCode::Internal, other.name())),
        }
    }

    /// What the rest of the app asks for, which no step mentions.
    fn answer_the_app(&self, sent: &Sent) -> Answered {
        let listed = |items: Value| Ok(json!({ "items": items, "next_cursor": null }));
        match sent.method {
            Method::DaemonStatus => Ok(json!(self.status())),
            Method::MigrationPlan => Ok(json!(MigrationPlanView {
                ready: true,
                maintenance_mode: false,
                schema_version: 7,
                supported_schema_version: 7,
                projection_version: 1,
                supported_projection_version: 1,
                items: Vec::new(),
            })),
            // The list is behind what the window reads by itself: a daemon where nothing moved
            // in between would hide what the window does with the second answer.
            Method::RunList => {
                let mut run = self.run_as_served(&self.served().at.run);
                run.revision = run.revision.saturating_sub(1);
                listed(json!([run]))
            }
            Method::WorkflowList => listed(json!(self.new_run.summaries())),
            Method::ProjectGet => Ok(json!(self.new_run.project)),
            Method::ProjectList => listed(json!([self.new_run.project.name])),
            Method::WorkspaceList => Ok(json!(WorkspaceListResult {
                items: vec![Workspace {
                    id: WORKSPACE.to_string(),
                    name: WORKSPACE.to_string(),
                    projects: vec![self.new_run.project.name.clone()],
                    project_access: Some(
                        [(self.new_run.project.name.clone(), Access::Approve)].into(),
                    ),
                    ..Workspace::default()
                }],
                can_manage: false,
            })),
            Method::DecisionMarkOpened => {
                let mut served = self.served();
                let place = sent.params["place"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                served.opened.push(place);
                let opened = served.opened.join(",");
                Ok(json!({ "ok": true, "detail": opened }))
            }
            Method::ConfigGet if !sent.params["scope"].is_null() => Ok(json!({
                "scope": sent.params["scope"],
                "source": runners()?.source,
                "revision": "rev",
            })),
            Method::ConfigEdit => {
                let asked: ConfigEditParams = (serde_json::from_value(sent.params.clone()))
                    .map_err(|error| refusal(ErrorCode::Invalid, &error.to_string()))?;
                let edited = form(&asked.source, ConfigScope::Project, &asked.edits, None);
                let edited =
                    edited.map_err(|error| refusal(ErrorCode::Internal, &error.to_string()))?;
                Ok(json!(edited))
            }
            Method::ConfigCheck => Ok(json!({ "ok": true, "diagnostics": [] })),
            Method::RunPreflight => {
                let asked: RunPreflightParams = (serde_json::from_value(sent.params.clone()))
                    .map_err(|error| refusal(ErrorCode::Invalid, &error.to_string()))?;
                let says = Verdict::default();
                Ok(json!(self.new_run.report(&asked.run, asked.mode, says)))
            }
            Method::RunPlan => Ok(plan()),
            Method::RunReceipt => Ok(self.served().receipt.clone()),
            Method::ProviderPrices => Ok(json!(self.served().prices)),
            Method::RunChanges => Ok(changes()),
            Method::RunEvents | Method::DecisionList | Method::InitiativeList => listed(json!([])),
            _ => Ok(json!({ "ok": true })),
        }
    }

    fn status(&self) -> DaemonStatusView {
        DaemonStatusView {
            version: "0.1.0".to_string(),
            uptime_secs: 1,
            sandbox_backend: "seatbelt".to_string(),
            live_runs: 1,
            waiting_runs: 0,
            socket_path: String::new(),
            build_id: None,
            exe_path: None,
            exe_fingerprint: None,
            instance_id: None,
            active_clients: 1,
            failed_deliveries: 0,
            maintenance_reason: self.served().maintenance.clone(),
            warnings: Vec::new(),
            trust: Default::default(),
            notices: Vec::new(),
        }
    }

    /// Answers `sent`, or says where its answer comes from.
    fn take(&self, sent: Sent) -> Result<Answered, oneshot::Receiver<Answered>> {
        let method = sent.method;
        if !is_a_read(&sent) {
            let (answer, waits) = oneshot::channel();
            if method == Method::SideChatGet {
                self.served().chat_wait = Some(answer);
                return Err(waits);
            }
            if is_an_act(method) {
                let mut served = self.served();
                served.sent.push_back(sent.clone());
                served.unanswered.push(Waits { sent, answer });
                return Err(waits);
            }
            return Ok(self.answer_the_app(&sent));
        }
        let mut served = self.served();
        let is_of_the_app = method == Method::RunGet
            && (std::mem::take(&mut served.fills_a_gap) || std::mem::take(&mut served.comes_back));
        let session = sent.params["session_id"].as_str();
        let counts = method != Method::RunVoice
            || served
                .counted
                .iter()
                .any(|counted| Some(counted.as_str()) == session);
        let (answer, waits) = oneshot::channel();
        if served.holds && !is_of_the_app && counts {
            served.reads.push(method.name().to_string());
            served.held.push(Waits { sent, answer });
            return Err(waits);
        }
        if method == Method::SideChatGet {
            served.chat_opens = Some(answer);
            return Err(waits);
        }
        drop(served);
        Ok(self.read(&sent))
    }
}

/// Gives a request its answer. One the window let go is nobody's to answer.
fn tell(answer: oneshot::Sender<Answered>, what: Answered) {
    // best-effort: a window that closed its side chat waits for nothing.
    let _ = answer.send(what);
}

impl DesktopTransport for ScriptDaemon {
    fn connected_role(&self) -> Option<Role> {
        Some(self.role)
    }

    fn notifications(&self) -> Option<broadcast::Receiver<EpochNotification>> {
        Some(self.pushes.subscribe())
    }

    fn losses(&self) -> Option<broadcast::Receiver<u64>> {
        Some(self.losses.subscribe())
    }

    fn reconnect(&self, _: u64) -> BoxFuture<'_, bool> {
        let is_there = self.served().is_there;
        self.moved_on();
        Box::pin(async move { is_there })
    }

    fn invoke<'a>(&'a self, method: Method, params: Value) -> BoxFuture<'a, Answered> {
        Box::pin(async move {
            let taken = self.take(Sent { method, params });
            self.moved_on();
            let waits = match taken {
                Ok(answer) => return answer,
                Err(waits) => waits,
            };
            let gone = |_| Err(refusal(ErrorCode::Unavailable, "The case ended."));
            let answer = waits.await.unwrap_or_else(gone);
            self.moved_on();
            answer
        })
    }
}

/// The parts of the plan the script points at. Its thread leaves them out, and a window shows
/// them.
const TASKS: [(&str, &str, &str); 2] = [
    ("cap", "Cap the delay at one minute", "src/retry.rs"),
    (
        "overflow",
        "Stop the overflow at attempt 64",
        "src/attempt.rs",
    ),
];

/// The runners of the project, as its Settings read them.
fn runners() -> Result<ConfigForm, ProtocolError> {
    let runners = ["builder", "reviewer"].map(|name| ConfigEdit::Set {
        path: vec!["runners".into(), name.into()],
        value: json!({ "provider": "claude", "model": "opus" }),
    });
    form("", ConfigScope::Project, &runners, None)
        .map_err(|error| refusal(ErrorCode::Internal, &error.to_string()))
}

fn choices() -> Value {
    json!([{
        "id": "where",
        "question": "Where does the cap live?",
        "choice": "In a constant",
        "why": "Every caller goes through one function.",
    }])
}

fn thread_with_parts(thread: RunThread, at_the_task: Option<&SessionId>) -> Value {
    let mut thread = json!(thread);
    let entries = thread["entries"].as_array_mut().into_iter().flatten();
    for body in entries.map(|entry| &mut entry["body"]) {
        if body["kind"] != "plan" || body["standing"] == "replaced" {
            continue;
        }
        let state = if body["standing"] == "proposed" {
            TaskState::Proposed
        } else {
            TaskState::Pending
        };
        let tasks = TASKS.map(|(id, title, path)| {
            json!({
                "id": id,
                "title": title,
                "paths": [path],
                "proof": "with a proof",
                "state": state,
                "sessions": [],
            })
        });
        body["tasks"] = json!(tasks);
        if let Some(session) = at_the_task {
            body["tasks"][0]["state"] = json!(TaskState::Running);
            body["tasks"][0]["sessions"] = json!([session]);
        }
        body["choices"] = choices();
    }
    thread
}

fn plan() -> Value {
    let tasks = TASKS.map(|(id, title, path)| {
        json!({
            "id": id,
            "title": title,
            "scope": [path],
            "criteria": [{ "proves": title, "cmd": "cargo test cap", "proof": ["tests/retry.rs"] }],
            "changes": [{ "at": path, "what": title, "code": "const CAP: u64 = 60;" }],
        })
    });
    json!({
        "plan": {
            "summary": "Caps the delay and stops the overflow.",
            "design": "The wait is the smaller of the two.",
            "risks": ["A customer who relies on longer waits."],
            "out_of_scope": ["How many times it retries."],
            "choices": choices(),
            "tasks": tasks,
        },
        "base_criteria": [],
        "proof_files": { "tests/retry.rs": "#[test]\nfn caps() {\n    assert!(true);\n}" },
    })
}

/// A change with the line the script quotes at both of its sides.
fn changes() -> Value {
    let mut lines: Vec<Value> = (1..QUOTED_LINE)
        .map(|at| json!({ "kind": "context", "old": at, "new": at, "text": format!("line {at}") }))
        .collect();
    lines.push(json!({ "kind": "removed", "old": QUOTED_LINE, "text": QUOTED_CODE }));
    lines.push(json!({ "kind": "added", "new": QUOTED_LINE, "text": QUOTED_CODE }));
    json!({
        "base": "5303514",
        "head": "9f3e1c7",
        "files": [{ "path": "src/retry.rs", "added": 1, "removed": 1, "lines": lines, "cut": 0 }],
    })
}
