use futures::StreamExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{AgentEvent, AgentOutcome, AgentSession, Budget, TurnRequest};
use yunta_core::process::mark::SessionMark;
use yunta_core::process::signal::{liveness, signal_process, Liveness, Signal};
use yunta_core::process::stream::StreamGuard;
use yunta_core::process::subprocess::{self, Launch, LaunchInput, LineParser, StdioLaunch};
use yunta_core::process::SearchPath;
use yunta_core::{Pid, ProviderId, Redactor, RunId, SessionId};
use yunta_testkit_core::adapter::{child_pid_fifo, grandchild_pid, wait_until_gone};

/// Parses lines of the form `OPEN:<id>`, `NOTE:<text>`, or `DONE:<summary>`
/// emitted by a persistent multi-turn echo script.
struct EchoParser;

impl LineParser for EchoParser {
    fn parse(&mut self, line: &str) -> Vec<AgentEvent> {
        if let Some(id) = line.strip_prefix("OPEN:") {
            vec![AgentEvent::SessionOpened {
                session_id: SessionId::from(id),
                model: None,
                fence: None,
            }]
        } else if let Some(text) = line.strip_prefix("NOTE:") {
            vec![AgentEvent::Note {
                text: text.to_string(),
            }]
        } else if let Some(summary) = line.strip_prefix("DONE:") {
            vec![AgentEvent::Completed {
                result: AgentOutcome {
                    summary: summary.to_string(),
                },
            }]
        } else {
            Vec::new()
        }
    }
}

/// Processes a test started, killed when it ends, passed or not.
struct Started(Vec<Pid>);

impl Drop for Started {
    fn drop(&mut self) {
        for pid in &self.0 {
            // best-effort: a process already gone is what the test wanted.
            let _ = signal_process(*pid, Signal::SIGKILL);
        }
    }
}

async fn open_echo_session(dir: &Path, script: &str) -> subprocess::SubprocessSession {
    let env = SessionEnv::default();
    let mark = SessionMark::new(&RunId::from("01HZYXW8M6D4V2T0R9Q7P5N3M1"));
    subprocess::open(Launch {
        provider: ProviderId::from_static("stdio-test"),
        binary: Path::new("/bin/sh"),
        search_path: &SearchPath::default(),
        args: vec!["-c".into(), script.into()],
        cwd: dir,
        env: &env,
        redactor: Redactor::default(),
        mark: &mark,
        input: LaunchInput::Persistent,
        parser: Box::new(EchoParser),
        guard: StreamGuard::default(),
        held: None,
    })
    .await
    .unwrap()
}

async fn run_echo_turn(
    session: &mut subprocess::SubprocessSession,
    prompt: &str,
) -> Vec<AgentEvent> {
    let mut turn = session
        .send_turn(TurnRequest {
            prompt: prompt.into(),
            budget: Budget::default(),
        })
        .await
        .unwrap();
    turn.events().collect().await
}

fn note_and_done(text: &str) -> Vec<AgentEvent> {
    vec![
        AgentEvent::Note { text: text.into() },
        AgentEvent::Completed {
            result: AgentOutcome {
                summary: text.into(),
            },
        },
    ]
}

#[tokio::test]
async fn persistent_subprocess_session_runs_multiple_turns_on_one_open_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let script = "while IFS= read -r line; do echo 'OPEN:sess-1'; echo \"NOTE:$line\"; echo \"DONE:$line\"; done\n";
    let mut session = open_echo_session(dir.path(), script).await;

    let sess = SessionId::from("sess-1");
    let mut expected1 = vec![AgentEvent::SessionOpened {
        session_id: sess.clone(),
        model: None,
        fence: None,
    }];
    expected1.extend(note_and_done("first"));
    assert_eq!(run_echo_turn(&mut session, "first").await, expected1);
    assert_eq!(session.session_id(), Some(&sess));

    // Turn 2 writes to the same open stdin and suppresses the duplicate OPEN line.
    assert_eq!(
        run_echo_turn(&mut session, "second").await,
        note_and_done("second")
    );

    session.close_stdin().await.unwrap();
    session.allow_exit(Duration::from_secs(5)).await;
    let exit = session
        .exit()
        .await
        .unwrap()
        .expect("process exited on EOF");
    assert_eq!(exit.end, yunta_core::events::SessionEnd::Code { code: 0 });
}

/// Spawns a child in its own group under the leader and an orphaned process
/// carrying the session mark, then loops reading stdin lines and echoing them.
fn persistent_tree_script(under: &Path, orphaned: &Path) -> String {
    format!(
        "perl -e 'setpgrp(0, 0); open(my $f, \">\", $ARGV[0]) or die; print $f $$; close $f; exec \"sleep\", \"600\"' {under} < /dev/null > /dev/null 2>&1 &\n\
         sh -c 'python3 -c \"import os, sys, time; os.setpgrp(); f = open(sys.argv[1], \\\"w\\\"); f.write(str(os.getpid())); f.close(); time.sleep(600)\" \"$0\" < /dev/null > /dev/null 2>&1 &' {orphaned}\n\
         while IFS= read -r line; do echo \"reply:$line\"; done",
        under = under.display(),
        orphaned = orphaned.display()
    )
}

#[tokio::test]
async fn spawn_stdio_roundtrips_lines_and_kill_cleans_pgid_and_marked_tree() {
    let dir = tempfile::tempdir().unwrap();
    let (under_dir, orphaned_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let under = child_pid_fifo(under_dir.path());
    let orphaned = child_pid_fifo(orphaned_dir.path());
    let env = SessionEnv::default();
    let mark = SessionMark::new(&RunId::from("01HZYXW8M6D4V2T0R9Q7P5N3M2"));

    let (mut handle, mut stdin, mut rx) = subprocess::spawn_stdio(StdioLaunch {
        provider: ProviderId::from_static("stdio-kill"),
        binary: Path::new("/bin/sh"),
        search_path: &SearchPath::default(),
        args: vec!["-c".into(), persistent_tree_script(&under, &orphaned)],
        cwd: dir.path(),
        env: &env,
        redactor: Redactor::default(),
        mark: &mark,
        held: None,
    })
    .await
    .unwrap();

    let mut started = Started(Vec::new());
    for fifo in [&under, &orphaned] {
        let pid: u32 = grandchild_pid(fifo).await.parse().unwrap();
        started.0.push(Pid::try_from(pid).unwrap());
    }
    let pgid = handle.pgid().expect("active stdio handle exposes pgid");

    stdin.write_all(b"ping-1\n").await.unwrap();
    stdin.flush().await.unwrap();
    assert_eq!(rx.recv().await.as_deref(), Some("reply:ping-1"));

    stdin.write_all(b"ping-2\n").await.unwrap();
    stdin.flush().await.unwrap();
    assert_eq!(rx.recv().await.as_deref(), Some("reply:ping-2"));

    handle.kill().await.unwrap();
    drop(stdin);
    assert_eq!(handle.pgid(), None);
    assert_eq!(liveness(pgid), Liveness::Dead);
    for pid in &started.0 {
        wait_until_gone(*pid).await;
    }
}

#[tokio::test]
async fn spawn_stdio_drop_cleans_pgid_and_marked_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let (under_dir, orphaned_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let under = child_pid_fifo(under_dir.path());
    let orphaned = child_pid_fifo(orphaned_dir.path());
    let env = SessionEnv::default();
    let mark = SessionMark::new(&RunId::from("01HZYXW8M6D4V2T0R9Q7P5N3M3"));

    let (handle, mut stdin, mut rx) = subprocess::spawn_stdio(StdioLaunch {
        provider: ProviderId::from_static("stdio-drop"),
        binary: Path::new("/bin/sh"),
        search_path: &SearchPath::default(),
        args: vec!["-c".into(), persistent_tree_script(&under, &orphaned)],
        cwd: dir.path(),
        env: &env,
        redactor: Redactor::default(),
        mark: &mark,
        held: None,
    })
    .await
    .unwrap();

    let mut started = Started(Vec::new());
    for fifo in [&under, &orphaned] {
        let pid: u32 = grandchild_pid(fifo).await.parse().unwrap();
        started.0.push(Pid::try_from(pid).unwrap());
    }
    let pgid = handle.pgid().expect("active stdio handle exposes pgid");

    stdin.write_all(b"hello\n").await.unwrap();
    stdin.flush().await.unwrap();
    assert_eq!(rx.recv().await.as_deref(), Some("reply:hello"));

    drop(handle);
    drop(stdin);
    drop(rx);

    wait_until_gone(pgid).await;
    for pid in &started.0 {
        wait_until_gone(*pid).await;
    }
}

#[tokio::test]
async fn subprocess_turn_cancel_interrupts_and_allows_exit() {
    let dir = tempfile::tempdir().unwrap();
    let env = SessionEnv::default();
    let mark = SessionMark::new(&RunId::from("01HZYXW8M6D4V2T0R9Q7P5N3M4"));
    let mut session = subprocess::open(Launch {
        provider: ProviderId::from_static("stdio-cancel"),
        binary: Path::new("/bin/sh"),
        search_path: &SearchPath::default(),
        args: vec!["-c".into(), "echo 'OPEN:sess-cancel'; sleep 30".into()],
        cwd: dir.path(),
        env: &env,
        redactor: Redactor::default(),
        mark: &mark,
        input: LaunchInput::Persistent,
        parser: Box::new(EchoParser),
        guard: StreamGuard::default(),
        held: None,
    })
    .await
    .unwrap();

    let mut turn = session
        .send_turn(TurnRequest {
            prompt: "start".into(),
            budget: Budget::default(),
        })
        .await
        .unwrap();
    let first = turn.events().next().await;
    assert_eq!(
        first,
        Some(AgentEvent::SessionOpened {
            session_id: SessionId::from("sess-cancel"),
            model: None,
            fence: None,
        })
    );

    turn.cancel().await.unwrap();
    session.allow_exit(Duration::from_secs(5)).await;
    session.kill().await.unwrap();
}

#[tokio::test]
async fn persistent_send_turn_after_immediate_exit_exposes_exit_code_and_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open_echo_session(dir.path(), "echo 'fatal: auth failed' >&2; exit 42").await;
    session.allow_exit(Duration::from_secs(10)).await;

    let mut turn = session
        .send_turn(TurnRequest {
            prompt: "hello".into(),
            budget: Budget::default(),
        })
        .await
        .expect("BrokenPipe on send_turn should yield turn stream to EOF");
    let events: Vec<_> = turn.events().collect().await;
    assert!(events.is_empty(), "{events:?}");
    drop(turn);

    let exit = session
        .exit()
        .await
        .unwrap()
        .expect("exited persistent child reports SessionExit");
    assert_eq!(exit.end, yunta_core::events::SessionEnd::Code { code: 42 });
    assert!(
        exit.stderr_tail
            .iter()
            .any(|line| line.contains("fatal: auth failed")),
        "expected stderr_tail to contain 'fatal: auth failed', got {:?}",
        exit.stderr_tail
    );
}
