//! A client cancels and retries calls on the same MCP socket a provider uses.

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::*;
use crate::tools::RunToolServer;

fn plan(command: &str) -> Value {
    let mut value = json!(plans::plan("Limit retries", vec![buildable("retry")]));
    value["steps"][0]["criteria"][0]["cmd"] = json!(command);
    value
}

fn tasks(command: &str) -> Value {
    json!({ "output": "tasks", "value": plan(command) })
}

fn finding(command: &str) -> Value {
    json!({
        "title": "A lost test", "severity": "major", "detail": "It was the only one.",
        "proposed_criterion": { "cmd": command, "proves": "The delay has a limit", "proof": [] },
    })
}

/// Sending lets one command finish. A closed sender means the command is gone.
type Check = (String, oneshot::Sender<()>);

async fn hold(started: mpsc::UnboundedSender<Check>, command: String) {
    let (finish, wait) = oneshot::channel();
    started.send((command, finish)).unwrap();
    wait.await.unwrap();
}

struct Client {
    socket: BufReader<UnixStream>,
    server: RunToolServer,
    checks: mpsc::UnboundedReceiver<Check>,
    kept: Kept,
    state: Arc<Mutex<SessionToolState>>,
    _dir: tempfile::TempDir,
}

impl Client {
    async fn open() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let Asking { mut handler, kept } = reviewing(dir.path());
        let rt = &mut handler.rt;
        rt.accepted_plan = Some(serde_json::from_value(plan("false")).unwrap());
        for (name, kind) in [
            ("spec", OutputType::Document(DocumentKind::Spec)),
            ("report", OutputType::Document(DocumentKind::Findings)),
            ("ready", OutputType::Bool),
        ] {
            rt.declared_outputs
                .insert(OutputName::parse(name).unwrap(), kind);
        }
        let state = Arc::clone(&rt.state);
        let (started, checks) = mpsc::unbounded_channel();
        let commands = started.clone();
        let evaluate = Arc::clone(&rt.eval_command);
        rt.eval_command = Arc::new(move |cmd, name, target| {
            let commands = commands.clone();
            let result = evaluate(cmd.clone(), name, target);
            Box::pin(async move {
                if cmd != "false" {
                    hold(commands, cmd).await;
                }
                result.await
            })
        });
        rt.live_check = Arc::new(move |_| {
            let started = started.clone();
            Box::pin(async move {
                hold(started, "check".into()).await;
                Ok(json!({ "passed": true }))
            })
        });

        let tools = vec![
            RunTool::Submit,
            RunTool::PatchSubmission,
            RunTool::PostFinding,
            RunTool::AnswerTest,
            RunTool::Check,
            RunTool::Findings,
        ];
        let blobs = Arc::clone(&rt.blobs);
        let max = rt.max_object_bytes;
        let server = RunToolServer::bind(
            &dir.path().join("t.sock"),
            tools,
            Arc::new(handler),
            blobs,
            max,
        )
        .await
        .unwrap();
        let socket = BufReader::new(UnixStream::connect(server.socket_path()).await.unwrap());
        let mut client = Self {
            socket,
            server,
            checks,
            kept,
            state,
            _dir: dir,
        };
        client
            .write(json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "cancel", "version": "1" }
                }
            }))
            .await;
        assert_eq!(
            client.read().await["result"]["protocolVersion"],
            "2025-06-18"
        );
        client
            .write(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        client
    }

    async fn write(&mut self, frame: Value) {
        self.socket
            .get_mut()
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.socket.read_line(&mut line).await.unwrap() > 0,
            "MCP socket closed"
        );
        serde_json::from_str(&line).unwrap()
    }

    async fn send(&mut self, id: u64, name: &str, arguments: Value) {
        self.write(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }))
        .await;
    }

    async fn cancel(&mut self, id: u64) {
        self.write(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "context deadline exceeded" }
        }))
        .await;
    }

    async fn reply(&mut self, id: u64) -> Result<Value, RuleId> {
        let frame = self.read().await;
        assert_eq!(frame["id"], id, "{frame}");
        let content = &frame["result"]["structuredContent"];
        if frame["result"]["isError"] == true {
            return Err(serde_json::from_value(content["refused"]["rule"].clone()).unwrap());
        }
        assert_eq!(content["ok"], true, "{frame}");
        Ok(content["result"].clone())
    }

    async fn submit(&mut self, id: u64, args: Value) -> Result<Value, RuleId> {
        self.send(id, "submit", args).await;
        self.reply(id).await
    }

    async fn started(&mut self, command: &str) -> oneshot::Sender<()> {
        let (name, finish) = timeout(Duration::from_secs(5), self.checks.recv())
            .await
            .expect("command does not start")
            .unwrap();
        assert_eq!(name, command);
        finish
    }

    async fn pending(&mut self, id: u64, command: &str) -> oneshot::Sender<()> {
        let reply = self.submit(id, tasks(command)).await.unwrap();
        assert_eq!(reply["accepted"], false);
        assert!(
            reply["running"].as_str().unwrap().contains(command),
            "{reply}"
        );
        let running = self.started(command).await;
        assert!(!running.is_closed());
        running
    }

    fn last_submission(&self) -> Option<(String, Value)> {
        self.state.lock().unwrap().last_submission.clone()
    }
}

/// A second submit waits behind the first when the client cancels both.
/// Reached by: `crates/engine/src/tools/mod.rs`, `crates/engine/src/tools/gate.rs`, `crates/engine/src/tools/session_handler/submission.rs`
#[tokio::test]
async fn cancelling_a_running_and_a_queued_submit_leaves_only_the_next_plan() {
    let mut client = Client::open().await;
    client.send(1, "submit", tasks("blocked")).await;
    let mut blocked = client.started("blocked").await;
    client.send(2, "submit", tasks("queued")).await;
    client.cancel(2).await;
    client.send(3, "findings", json!({})).await;
    client.reply(3).await.unwrap();
    assert!(!blocked.is_closed());
    client.cancel(1).await;
    timeout(Duration::from_secs(5), blocked.closed())
        .await
        .unwrap();

    assert_eq!(
        client.submit(4, tasks("false")).await.unwrap()["accepted"],
        true
    );
    assert!(client.checks.try_recv().is_err());
    assert_eq!(client.kept.recorded(), ["document_accepted"]);
    assert_eq!(
        client.last_submission(),
        Some(("tasks".into(), plan("false")))
    );
}

/// Cancellation drops the command even when the tool writes something other than a plan.
/// Reached by: `crates/engine/src/tools/mod.rs`, `crates/engine/src/tools/session_handler.rs`, `crates/engine/src/tools/session_handler/submission.rs`
#[tokio::test]
async fn cancelling_each_command_tool_keeps_the_draft_and_leaves_no_events() {
    let mut client = Client::open().await;
    let draft = Some(("tasks".to_owned(), plan("seed")));
    client.state.lock().unwrap().last_submission = draft.clone();
    let patch = json!({ "path": "/steps/0/criteria/0/cmd", "value": "patch" });
    let proof = json!({ "output": "spec", "value": { "tasks": { "retry": {
        "files": [{ "path": "src/retry.rs", "content": "// test" }],
        "tests": [{ "cmd": "proof", "proves": "A finite delay" }]
    }}}});
    let mut post = finding("post");
    post["location"] = json!({ "kind": "tree", "path": "src/retry.rs" });
    let answer = json!({
        "path": "tests/gone.rs", "agrees": false, "says": "Coverage drops.",
        "finding": finding("answer")
    });
    for (id, tool, arguments, command) in [
        (1, "patch_submission", patch, "patch"),
        (2, "submit", proof, "proof"),
        (3, "post_finding", post, "post"),
        (4, "answer_test", answer, "answer"),
        (5, "check", json!({}), "check"),
    ] {
        client.send(id, tool, arguments).await;
        let mut running = client.started(command).await;
        client.cancel(id).await;
        timeout(Duration::from_secs(5), running.closed())
            .await
            .unwrap();
    }
    client.server.close().await;
    assert!(client.kept.recorded().is_empty());
    assert_eq!(client.state.lock().unwrap().last_submission, draft);
}

/// A scalar changes session state without emitting an event, so the gate must refuse it too.
/// Reached by: `crates/engine/src/tools/mod.rs`, `crates/engine/src/tools/gate.rs`, `crates/engine/src/tools/session_handler/submission.rs`
#[tokio::test]
async fn a_turn_takes_no_calls_after_interrupt_or_finish_and_close_stops_its_command() {
    let mut client = Client::open().await;
    let gate = client.server.gate();
    let first = gate.begin_turn(1);
    client.send(1, "submit", tasks("first")).await;
    let running = client.started("first").await;
    gate.interrupt_turn();
    assert_eq!(client.reply(1).await, Err(RuleId::SessionOver));
    let scalar = json!({ "output": "ready", "value": true });
    assert_eq!(
        client.submit(2, scalar.clone()).await,
        Err(RuleId::SessionOver)
    );
    first.finish().await;
    assert!(running.is_closed());
    assert_eq!(client.submit(3, scalar).await, Err(RuleId::SessionOver));
    assert_eq!(client.last_submission(), None);
    assert!(client.state.lock().unwrap().accepted_outputs.is_empty());

    let second = gate.begin_turn(2);
    assert_eq!(
        client.submit(4, tasks("false")).await.unwrap()["accepted"],
        true
    );
    client.send(5, "submit", tasks("closing")).await;
    let closing = client.started("closing").await;
    let socket = client.server.socket_path().to_owned();
    client.server.close().await;
    assert!(closing.is_closed());
    assert!(gate.is_closed());
    assert!(!socket.exists());
    second.finish().await;
    assert_eq!(client.kept.recorded(), ["document_accepted"]);
}

/// The log can get ahead of the notifications that open and interrupt a tool turn.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/tools/gate.rs`
#[tokio::test]
async fn an_interrupt_applies_to_the_turn_in_the_log_even_if_the_notifications_cross() {
    let mut client = Client::open().await;
    let gate = client.server.gate();
    let scalar = json!({ "output": "ready", "value": true });
    // The interrupt is recorded after turn 3 starts, before the server hears of that start.
    gate.interrupt_through(4);
    let first = gate.begin_turn(3);
    assert_eq!(
        client.submit(1, scalar.clone()).await,
        Err(RuleId::SessionOver)
    );
    first.finish().await;

    // An earlier interrupt reaches the server after the next turn opens.
    let next = gate.begin_turn(6);
    assert!(!gate.interrupt_through(3));
    assert_eq!(client.submit(2, scalar).await.unwrap()["accepted"], true);
    next.finish().await;
}

/// A retry waits on the same check. Only a call that takes its answer publishes the document.
/// Reached by: `crates/engine/src/tools/session_handler/submission.rs`, `crates/engine/src/tools/gate.rs`
#[tokio::test(start_paused = true)]
async fn a_retry_and_a_poll_run_the_command_once_and_accept_the_plan_once() {
    let mut client = Client::open().await;
    let finish = client.pending(1, "slow").await;
    let poll = json!({ "output": "tasks" });
    assert_eq!(
        client.submit(2, json!({ "output": "spec" })).await,
        Err(RuleId::Shape)
    );
    for (id, args) in [(3, tasks("slow")), (4, poll.clone())] {
        let waiting = client.submit(id, args).await.unwrap();
        assert_eq!(waiting["accepted"], false);
        assert!(waiting["running"].is_string());
    }
    assert!(client.kept.recorded().is_empty());
    assert_eq!(client.last_submission(), None);
    assert!(client.checks.try_recv().is_err());
    finish.send(()).unwrap();
    assert_eq!(
        client.submit(5, poll.clone()).await.unwrap()["accepted"],
        true
    );
    assert_eq!(client.submit(6, poll).await, Err(RuleId::Shape));
    assert_eq!(client.kept.recorded(), ["document_accepted"]);
    assert_eq!(
        client.last_submission(),
        Some(("tasks".into(), plan("slow")))
    );
}

/// Reached by: `crates/engine/src/tools/session_handler/submission.rs`, `crates/engine/src/tools/gate.rs`
#[tokio::test(start_paused = true)]
async fn replacing_a_pending_plan_retires_it_even_when_the_new_value_needs_no_command() {
    let mut client = Client::open().await;
    let poll = json!({ "output": "tasks" });
    let first = client.pending(1, "first").await;
    assert_eq!(
        client.submit(2, tasks("false")).await.unwrap()["accepted"],
        true
    );
    assert!(first.is_closed());
    assert_eq!(client.submit(3, poll.clone()).await, Err(RuleId::Shape));

    let second = client.pending(4, "second").await;
    let scalar = json!({ "output": "ready", "value": true });
    assert_eq!(client.submit(5, scalar).await.unwrap()["accepted"], true);
    assert!(second.is_closed());
    assert_eq!(client.submit(6, poll.clone()).await, Err(RuleId::Shape));

    let third = client.pending(7, "third").await;
    let malformed = json!({ "output": "tasks", "value": {} });
    assert!(client.submit(8, malformed).await.is_err());
    assert!(third.is_closed());
    assert_eq!(client.submit(9, poll).await, Err(RuleId::Shape));
    assert_eq!(client.kept.recorded(), ["document_accepted"]);
}

/// Reached by: `crates/engine/src/tools/session_handler/submission.rs`, `crates/engine/src/tools/gate.rs`
#[tokio::test(start_paused = true)]
async fn a_pending_plan_rejects_a_null_poll_and_does_not_follow_the_next_turn() {
    let mut client = Client::open().await;
    let gate = client.server.gate();
    let turn = gate.begin_turn(1);
    let old = client.pending(1, "old").await;
    let null = json!({ "output": "tasks", "value": null });
    assert_eq!(client.submit(2, null).await, Err(RuleId::Shape));
    let running = client.pending(3, "current").await;
    assert!(old.is_closed());
    turn.finish().await;
    assert!(running.is_closed());
    let _next = gate.begin_turn(2);
    assert_eq!(
        client.submit(4, json!({ "output": "tasks" })).await,
        Err(RuleId::Shape)
    );
    assert!(client.kept.recorded().is_empty());
}

/// A second caller spends part of its wait in the queue. Two replies fit in one minute.
/// Reached by: `crates/engine/src/tools/session_handler/submission.rs`
#[tokio::test(start_paused = true)]
async fn a_queued_poll_shares_its_deadline_with_its_wait_for_the_command() {
    let mut client = Client::open().await;
    client.send(1, "submit", tasks("slow")).await;
    let running = client.started("slow").await;
    client.send(2, "submit", json!({ "output": "tasks" })).await;
    let mut ids = timeout(Duration::from_secs(60), async {
        let mut ids = Vec::new();
        for _ in 0..2 {
            let frame = client.read().await;
            let id = frame["id"].as_u64().unwrap();
            let content = &frame["result"]["structuredContent"];
            if id == 1 || frame["result"]["isError"] != true {
                assert!(content["result"]["running"].is_string(), "{frame}");
            }
            ids.push(id);
        }
        ids
    })
    .await
    .unwrap();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);
    assert!(!running.is_closed());
    client.server.close().await;
    assert!(running.is_closed());
}

/// Only an advisory check can return an incomplete result. A finding needs the real verdict.
/// Reached by: `crates/engine/src/tools/session_handler.rs`, `crates/engine/src/tools/session_handler/submission.rs`
#[tokio::test(start_paused = true)]
async fn a_live_check_can_return_early_but_a_finding_waits_for_its_verdict() {
    let mut client = Client::open().await;
    client.send(1, "check", json!({})).await;
    let result = client.reply(1).await.unwrap();
    assert_eq!(result["passed"], false);
    assert_eq!(result["incomplete"], true);
    assert!(client.started("check").await.is_closed());

    let mut issue = finding("slow");
    issue["id"] = json!(FindingId::example());
    issue["location"] = json!({ "kind": "tree", "path": "src/retry.rs" });
    let report = json!({ "output": "report", "value": { "findings": [issue] }});
    client.send(2, "submit", report).await;
    let mut finish = client.started("slow").await;
    assert!(timeout(TOOL_WAIT + Duration::from_secs(1), finish.closed())
        .await
        .is_err());
    assert!(client.kept.recorded().is_empty());
    finish.send(()).unwrap();
    assert_eq!(client.reply(2).await.unwrap()["accepted"], true);
    assert_eq!(
        client.kept.recorded(),
        ["document_accepted", "finding_posted"]
    );
}

/// The log can carry an interrupt before the provider hears it. A retry must see the
/// interrupt, including when accepting the output needs no event of its own.
/// Reached by: `crates/engine/src/tools/session_handler.rs`, `crates/engine/src/tools/session_handler/submission.rs`, `crates/engine/src/exec_loop/session.rs`
#[test]
fn an_interrupt_that_wins_the_append_leaves_no_part_of_a_report() {
    let dir = tempfile::tempdir().unwrap();
    let Asking { mut handler, kept } = reviewing(dir.path());
    let rt = &mut handler.rt;
    rt.declared_outputs.insert(
        OutputName::parse("report").unwrap(),
        OutputType::Document(DocumentKind::Findings),
    );
    rt.declared_outputs
        .insert(OutputName::parse("ready").unwrap(), OutputType::Bool);
    let session = rt.session_id.clone();
    let writer = kept.clone();
    rt.append_together = Arc::new(move |log, _, bodies| {
        assert!(log.is_empty());
        assert!(matches!(
            &bodies[..],
            [
                EventBody::DocumentAccepted {
                    doc_kind: DocumentKind::Findings,
                    ..
                },
                EventBody::FindingPosted { .. },
            ]
        ));
        writer.append(EventBody::MessageAccepted {
            session: session.clone(),
            text: Digest::of_bytes(b"stop"),
            interrupt: true,
            idempotency_key: None,
        });
        Ok(None)
    });
    let report = json!({
        "output": "report", "value": { "findings": [{
            "id": FindingId::example(), "severity": "major", "title": "A lost test",
            "detail": "It was the only one.", "location": { "kind": "tree", "path": "a.rs" }
        }]}
    });
    for args in [
        report,
        json!({ "output": "ready", "value": true }),
        tasks("true"),
    ] {
        let err = call_tool(&handler, RunTool::Submit, args).unwrap_err();
        assert_eq!(err.rule, RuleId::SessionOver);
    }
    assert_eq!(kept.recorded(), ["message_accepted"]);
    let state = handler.rt.state.lock().unwrap();
    assert!(state.last_submission.is_none());
    assert!(state.accepted_outputs.is_empty());
    assert!(state.posted_findings.is_empty());
}

/// Without Git the call owns the command until it finishes or the caller cancels.
/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/tools/session_handler/submission.rs`
#[tokio::test(start_paused = true)]
async fn a_plan_without_git_keeps_the_command_timeout_and_stops_with_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = planner(dir.path());
    rt.has_base_checkout = false;
    let (started, mut commands) = mpsc::unbounded_channel();
    let evaluate = rt.eval_command;
    rt.eval_command = Arc::new(move |cmd, name, target| {
        assert!(matches!(target, CommandEvalTarget::CurrentTree));
        let started = started.clone();
        let result = evaluate(cmd.clone(), name, target);
        Box::pin(async move {
            hold(started, cmd).await;
            result.await
        })
    });
    let handler = SessionRunToolHandler::new(rt);
    let call = ToolCall::open();
    let mut pending = handler.handle(&call, RunTool::Submit, tasks("cancelled"));
    let (_, waiting) = tokio::select! {
        reply = &mut pending => panic!("unexpected reply: {reply:?}"),
        command = commands.recv() => command.unwrap(),
    };
    drop(pending);
    assert!(waiting.is_closed());

    let (reply, ()) = tokio::join!(
        biased;
        handler.handle(&call, RunTool::Submit, tasks("slow")),
        async {
            let (cmd, finish) = commands.recv().await.unwrap();
            assert_eq!(cmd, "slow");
            tokio::time::advance(TOOL_WAIT + Duration::from_secs(1)).await;
            finish.send(()).unwrap();
        }
    );
    assert_eq!(reply.unwrap()["accepted"], true);
}
