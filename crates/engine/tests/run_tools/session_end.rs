//! A check its session's cancellation cuts short: the running criterion stops
//! with the cancellation token and leaves no finished check behind.

use super::*;

/// A task whose one criterion runs until its session's cancellation ends it.
fn slow_task() -> yunta_core::Task {
    yunta_core::yaml::parse(
        r#"
id: T001
title: Write the greeting
scope: [hello.txt]
criteria:
  - cmd: sleep 30
"#,
    )
    .unwrap()
}

/// Whether the log holds the question a check of the task asked.
fn check_started(host: &ToolsHost) -> bool {
    host.events().iter().any(|event| {
        matches!(
            event.payload(),
            Some(EventPayload::Tasks(TaskEvent::CheckStarted(_)))
        )
    })
}

/// Cancelling the session while `yunta_check_task` is evaluating cuts the
/// running criterion short without waiting the full timeout or recording a
/// finished check.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_check_its_sessions_cancellation_cuts_short_stops_cleanly() {
    let owner = yunta_testkit::Owner::new();
    let repo = tempfile::tempdir().unwrap();
    yunta_testkit::init_repo(repo.path());
    let unit = yunta_engine::Unit {
        from: yunta_engine::head_tree(repo.path(), owner.supervision())
            .await
            .unwrap(),
        base: yunta_engine::head_commit(repo.path(), owner.supervision())
            .await
            .unwrap(),
        ..unit_at(repo.path().to_path_buf())
    };
    let host = ToolsHost::over(BLACKBOARD_WORKFLOW);
    let access = host.task_access(slow_task(), unit);
    let stop = access.cancel.clone();
    let session = host.task_session("implement", access).await;
    let client = client_for(&session, None).await.unwrap();

    let asking = tokio::spawn(async move {
        let params = rmcp::model::CallToolRequestParams::new("yunta_check_task");
        let answer = client.call_tool(params).await;
        let _ = client.cancel().await;
        answer
    });
    yunta_testkit::wait_until_async(
        || std::future::ready(check_started(&host)),
        || "the task check never started".to_string(),
    )
    .await;

    stop.cancel();
    let answer = tokio::time::timeout(yunta_testkit::WAIT_DEADLINE, asking)
        .await
        .expect("yunta_check_task stops promptly when cancelled")
        .unwrap();
    assert_cancelled_check(answer);
    let finished: Vec<String> = host
        .events()
        .iter()
        .filter_map(|event| event.payload())
        .filter(|payload| matches!(payload, EventPayload::Tasks(TaskEvent::CheckAnswered(_))))
        .map(|payload| format!("{payload:?}"))
        .collect();
    assert!(finished.is_empty(), "{finished:?}");
}

fn assert_cancelled_check(answer: Result<rmcp::model::CallToolResult, rmcp::ServiceError>) {
    if let Ok(res) = answer {
        let text = text_of(&res);
        assert!(
            res.is_error.unwrap_or(false) || text.contains("cancelled") || text.contains("stopped"),
            "expected cancellation response, got {res:?}"
        );
    }
}
