//! What a test of an adapter needs before it can assert anything: a
//! session request, the events a session produced, a scripted CLI's
//! output on disk, and a rendezvous with the process that CLI spawned.
//!
//! Each adapter's tests used to carry their own copy of these. One copy
//! is what keeps the three suites asking the same question — a request
//! that gains a field reaches every adapter's tests at once, and a
//! rendezvous that is a poll in one file and a fifo in another stops
//! being possible.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use yunta_core::fence::{Advice, Fence};
use yunta_core::protected::Protected;
use yunta_core::rail::{RailCommand, RailEndpoint};

use futures::StreamExt;
use yunta_core::events::SessionExit;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{
    AgentEvent, AgentSession, Budget, PermissionProfile, ProviderRuntime, SessionOpenRequest, Turn,
    TurnRequest,
};
use yunta_core::process::signal::{liveness, Liveness};
use yunta_core::{Confinement, ConfinementInput, EditSandbox, Pid, Unbuildable};

/// A session open request with nothing declared: the baseline a test varies
/// one field of, so what it asserts about is the field it set. Its
/// confinement is the edit session a node that declares nothing gets
/// under the default network.
pub fn request(cwd: PathBuf) -> SessionOpenRequest {
    let cwd_scratch = cwd.join(".yunta-scratch");
    // An edit session with its network open is always buildable, so the
    // base request never refuses.
    let confinement = Confinement::of(ConfinementInput {
        profile: PermissionProfile::Edit,
        edit: EditSandbox::default(),
        scoped: false,
        network: yunta_core::network_asked(None, None),
        checkout: &cwd,
        artifact_dir: None,
        shared_dirs: &[],
        protected: Arc::new(Protected::default()),
        git_register: None,
    })
    .expect("an edit session with its network open is buildable");
    SessionOpenRequest {
        cwd,
        model: None,
        agent: None,
        effort: None,
        cli_config: yunta_core::CliConfig::Inherit,
        confinement,
        env: SessionEnv::default(),
        // A stub CLI is named by its path, which no search is needed for.
        search_path: yunta_core::process::SearchPath::default(),
        fence: Fence::everything(Advice::ReportFinding),
        rail_command: Some(RailCommand::new(PathBuf::from("yunta"))),
        // Where a hook would reach the engine: nothing listens there, and
        // a stub CLI never runs its hooks. The token is a value no output
        // carries: the child's environment is redacted from what a session
        // prints, and a common word would be cut out of unrelated text.
        rail: Some(RailEndpoint {
            url: "http://127.0.0.1:9/rail".to_string(),
            token: yunta_core::Secret::new("rail-token-7c1e5a90d24b".to_string()),
        }),
        budget: Budget::default(),
        adapter_settings: serde_json::Map::new(),
        skills: Vec::new(),
        run_tools_endpoint: None,
        artifact_dir: None,
        scratch_dir: cwd_scratch,
        mark: yunta_core::process::mark::SessionMark::new(&yunta_core::RunId::from(
            "01HZYXW8M6D4V2T0R9Q7P5N3K1",
        )),
    }
}

/// Resolves `req`'s confinement for the profile, edit sandbox, scope and
/// network a test states, the way the engine resolves one for a session
/// with no shared directories. Its artifact directory is the request's.
pub fn confine(
    req: &mut SessionOpenRequest,
    profile: PermissionProfile,
    edit: EditSandbox,
    scoped: bool,
    network: bool,
) -> Result<(), Unbuildable> {
    req.confinement = Confinement::of(ConfinementInput {
        profile,
        edit,
        scoped,
        network,
        checkout: &req.cwd,
        artifact_dir: req.artifact_dir.as_deref(),
        shared_dirs: &[],
        protected: Arc::new(Protected::default()),
        git_register: None,
    })?;
    Ok(())
}

/// A turn request with `prompt` and the default budget.
pub fn turn_request(prompt: impl Into<String>) -> TurnRequest {
    TurnRequest {
        prompt: prompt.into(),
        budget: Budget::default(),
    }
}

/// Every event `turn` produces, to the end of its stream.
pub async fn drain_turn(mut turn: Box<dyn Turn>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let mut stream = turn.events();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    events
}

/// Sends one turn with `prompt` on `session` and drains its events to the end.
pub async fn run_turn(
    session: &mut dyn AgentSession,
    prompt: impl Into<String>,
) -> yunta_core::Result<Vec<AgentEvent>> {
    let turn = session.send_turn(turn_request(prompt)).await?;
    Ok(drain_turn(turn).await)
}

/// Opens a session on `runtime`, sends one turn with `prompt`, and drains its
/// events to the end.
pub async fn open_and_drain_turn(
    runtime: &dyn ProviderRuntime,
    req: SessionOpenRequest,
    prompt: impl Into<String>,
) -> yunta_core::Result<Vec<AgentEvent>> {
    let mut session = runtime.open_session(req).await?;
    run_turn(&mut *session, prompt).await
}

/// Sends one baseline turn on `session` and drains every event it produces, to
/// the end of the turn's stream.
pub async fn drain(mut session: Box<dyn AgentSession>) -> Vec<AgentEvent> {
    run_turn(&mut *session, "do the thing")
        .await
        .expect("baseline turn opens")
}

/// The same, and how the session's process ended — the pair the engine
/// reads of a session whose stream said nothing terminal, so a test
/// reads both without draining twice.
pub async fn drain_for_exit(
    mut session: Box<dyn AgentSession>,
) -> yunta_core::Result<(Vec<AgentEvent>, Option<SessionExit>)> {
    let events = run_turn(&mut *session, "do the thing").await?;
    let exit = session.exit().await?;
    Ok((events, exit))
}

/// Writes `lines` as a file under `dir`, newline-terminated — what a
/// scripted CLI prints, as the adapter's parser meets it. An empty
/// script is an empty file, never a lone newline.
pub fn write_lines(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let contents = if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    };
    std::fs::write(&path, contents).expect("the script writes");
    path
}

/// Waits until `pid` names no process at all.
///
/// A process a group signal reached is a zombie until whoever adopted it
/// reaps it, and a zombie still answers a signal, so "the group is gone"
/// is a question with a moment of latency in it. The deadline turns a
/// survivor into a failed test rather than a hung one.
pub async fn wait_until_gone(pid: Pid) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while liveness(pid) != Liveness::Dead {
        assert!(
            std::time::Instant::now() < deadline,
            "`{pid}` outlived the session that owned it"
        );
        tokio::task::yield_now().await;
    }
}

/// The fifo a scripted CLI records its child pid into. A fifo, not a
/// plain file, so [`grandchild_pid`] blocks on it and wakes the instant
/// the stub writes: a rendezvous with the child rather than a poll of
/// the filesystem.
pub fn child_pid_fifo(dir: &Path) -> PathBuf {
    let path = dir.join("child.pid");
    let status = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .expect("mkfifo runs");
    assert!(status.success(), "mkfifo creates the child-pid fifo");
    path
}

/// How long a stub has to record its child's pid: far longer than a stub
/// takes to start its child, even on a loaded machine.
const PID_DEADLINE: Duration = Duration::from_secs(30);

/// The pid of the blocking child the stub spawned. The path is a fifo,
/// so the read blocks until the stub opens it and writes: an explicit
/// rendezvous, not a timed poll. The deadline turns a stub that never
/// records the pid into a failed test rather than a hung one.
pub async fn grandchild_pid(child_pid_fifo: &Path) -> String {
    recorded_pid(child_pid_fifo)
        .await
        .unwrap_or_else(|| panic!("the stub records the child pid before the deadline"))
}

/// The pid the stub recorded in `child_pid_fifo`, or `None` when it recorded
/// none within the deadline: for a test that says, when the stub never got
/// there, what the run did instead.
pub async fn recorded_pid(child_pid_fifo: &Path) -> Option<String> {
    recorded_pid_within(child_pid_fifo, PID_DEADLINE).await
}

pub(crate) async fn recorded_pid_within(
    child_pid_fifo: &Path,
    deadline: Duration,
) -> Option<String> {
    let fifo = child_pid_fifo.to_path_buf();
    let reading = fifo.clone();
    let mut reader = tokio::task::spawn_blocking(move || std::fs::read_to_string(reading));
    let Ok(read) = tokio::time::timeout(deadline, &mut reader).await else {
        // The reader blocks in `open` until a writer comes, and a runtime
        // waits for its blocking tasks before it ends: a writer of our own
        // releases it.
        // blocking: on a thread the runtime never waits for, in case the stub came first.
        std::thread::spawn(move || drop(std::fs::OpenOptions::new().write(true).open(fifo)));
        // best-effort: the reader only has to end; what it read is not looked at.
        let _ = reader.await;
        return None;
    };
    Some(
        read.expect("the pid reader joins")
            .expect("the child-pid fifo reads")
            .trim()
            .to_string(),
    )
}

#[cfg(test)]
mod tests;
