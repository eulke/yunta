//! Multi-turn `AgentSession` contract tests through `ProviderRuntime`,
//! `AgentSession`, and `Turn`: criterion retry, oscillation stop, in-place
//! scope/fence widening on `Decision::Grant`, `ContextExhausted` fresh session,
//! `Away` live reconnect + `resume_session` fallback, and `turn.cancel()` with
//! `interrupt -> allow_exit -> kill` fallback.

#[path = "multi_turn_session/dead_persistent.rs"]
mod dead_persistent;
#[path = "multi_turn_session/scripted.rs"]
mod scripted;
#[path = "multi_turn_session/tools.rs"]
mod tools;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dead_persistent::DeadPersistentRuntime;
use scripted::{drive_task, drive_task_result, drive_with, ScriptedRuntime, SessionPlan, TurnStep};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{
    completed_turn, opened_events, request_scope_and_assert_refused, simple_task,
    verify_granted_and_write,
};
use yunta_core::events::{
    EventPayload, FailureCause, RefusalCause, SessionDeath, SessionEnd, SessionEvent, SessionExit,
    TaskCause,
};
use yunta_core::port::{AgentError, AgentEvent, Policy, PolicyApplied};
use yunta_core::{Capabilities, Capability, FenceLevel, ScopeExpansionMode};
use yunta_engine::{TaskCycleError, TaskOutcome};

#[tokio::test]
async fn multi_turn_criterion_retry_reuses_single_live_session() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let plan = SessionPlan::from_turns(vec![
        TurnStep::of(|_, _| Box::pin(async move { completed_turn("missing") })),
        TurnStep::of(|req, _| {
            Box::pin(async move {
                std::fs::write(req.cwd.join("a.txt"), "ok\n").unwrap();
                completed_turn("wrote a.txt")
            })
        }),
    ]);
    let runtime = ScriptedRuntime::new(vec![plan]);
    let (report, events) = drive_task(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(report.outcome, TaskOutcome::Done),
        "{:?}",
        report.outcome
    );
    assert_eq!(runtime.counters.opens.load(Ordering::SeqCst), 1);
    assert_eq!(opened_events(&events), 1);
    assert_eq!(runtime.counters.turns_sent.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn multi_turn_oscillation_stop_ends_without_sending_third_turn() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let plan = SessionPlan::from_turns(vec![
        TurnStep::of(|_, _| Box::pin(async move { completed_turn("t1") })),
        TurnStep::of(|_, _| Box::pin(async move { completed_turn("t2") })),
    ]);
    let runtime = ScriptedRuntime::new(vec![plan]);
    let (report, events) = drive_task(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    assert!(matches!(report.outcome, TaskOutcome::Blocked { .. }));
    assert_eq!(opened_events(&events), 1);
    assert_eq!(runtime.counters.turns_sent.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn live_session_grant_widens_scope_and_fence_in_place_for_next_turn() {
    let task = simple_task(&["a.txt"], "test -f b.txt");
    let plan = SessionPlan::from_turns(vec![
        TurnStep::with_broker(|req, _, broker| {
            Box::pin(request_scope_and_assert_refused(req, broker))
        }),
        TurnStep::with_broker(|req, turn, broker| {
            Box::pin(verify_granted_and_write(req, turn, broker))
        }),
    ]);
    let runtime = ScriptedRuntime::new(vec![plan]);
    let (report, events) = drive_task(
        &task,
        &*runtime,
        ScopeExpansionMode::Rules,
        true,
        &CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(report.outcome, TaskOutcome::Done),
        "{:?}",
        report.outcome
    );
    assert_eq!(runtime.counters.opens.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.counters.resumes.load(Ordering::SeqCst), 0);
    assert_eq!(opened_events(&events), 1);
}

#[tokio::test]
async fn context_exhausted_releases_session_and_opens_a_fresh_session() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let exhausted = SessionPlan::from_turns(vec![TurnStep::of(|_, _| {
        Box::pin(async move {
            vec![AgentEvent::Failed {
                error: AgentError::message("context full"),
                cause: FailureCause::Refused(RefusalCause::ContextExhausted),
            }]
        })
    })]);
    let fresh = SessionPlan::from_turns(vec![TurnStep::of(|req, _| {
        Box::pin(async move {
            std::fs::write(req.cwd.join("a.txt"), "fresh\n").unwrap();
            completed_turn("fresh done")
        })
    })]);
    let runtime = ScriptedRuntime::new(vec![exhausted, fresh]);
    let (report, events) = drive_task(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(report.outcome, TaskOutcome::Done),
        "{:?}",
        report.outcome
    );
    assert_eq!(runtime.counters.opens.load(Ordering::SeqCst), 2);
    assert_eq!(opened_events(&events), 2);
    assert_eq!(runtime.counters.releases.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn away_reconnect_reuses_live_session_with_continue() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let plan = SessionPlan::from_turns(vec![
        TurnStep::of(|_, _| {
            Box::pin(async move {
                vec![AgentEvent::Failed {
                    error: AgentError::message("network drop"),
                    cause: FailureCause::Refused(RefusalCause::Unreachable),
                }]
            })
        }),
        TurnStep::of(|req, turn| {
            Box::pin(async move {
                assert!(
                    turn.prompt.contains("continue exactly where you left off"),
                    "unexpected prompt: {}",
                    turn.prompt
                );
                std::fs::write(req.cwd.join("a.txt"), "ok\n").unwrap();
                completed_turn("reconnected")
            })
        }),
    ]);
    let runtime = ScriptedRuntime::new(vec![plan]);
    let (report, events) = drive_task(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(report.outcome, TaskOutcome::Done),
        "{:?}",
        report.outcome
    );
    assert_eq!(runtime.counters.opens.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.counters.resumes.load(Ordering::SeqCst), 0);
    assert_eq!(opened_events(&events), 1);
}

#[tokio::test]
async fn away_reconnect_falls_back_to_resume_session_when_live_session_dies() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let mut dead = SessionPlan::from_turns(vec![TurnStep::of(|_, _| {
        Box::pin(async move {
            vec![AgentEvent::Failed {
                error: AgentError::message("network drop"),
                cause: FailureCause::Refused(RefusalCause::Unreachable),
            }]
        })
    })]);
    dead.fail_second_send_turn = true;
    let resumed = SessionPlan::from_turns(vec![TurnStep::of(|req, _| {
        Box::pin(async move {
            std::fs::write(req.cwd.join("a.txt"), "resumed\n").unwrap();
            completed_turn("resumed done")
        })
    })]);
    let runtime = ScriptedRuntime::new(vec![dead, resumed]);
    let (report, _) = drive_task(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(report.outcome, TaskOutcome::Done),
        "{:?}",
        report.outcome
    );
    assert_eq!(runtime.counters.resumes.load(Ordering::SeqCst), 1);
    let order = runtime.counters.call_order.lock().unwrap().clone();
    assert_eq!(
        order,
        vec!["kill", "exit", "release", "resume", "kill", "release"]
    );
}

#[tokio::test]
async fn cancel_calls_turn_cancel_then_interrupt_allow_exit_and_kill_fallback() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let started = Arc::new(Notify::new());
    let mut plan = SessionPlan::from_turns(vec![TurnStep {
        hang_until_cancel: true,
        on_stream_start: Some(Arc::clone(&started)),
        action: Box::new(|_, _, _| Box::pin(async move { Vec::new() })),
    }]);
    plan.ignore_interrupt = true;
    let runtime = ScriptedRuntime::new(vec![plan]);
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        started.notified().await;
        cancel_trigger.cancel();
    });
    let (report, _) = drive_task(&task, &*runtime, ScopeExpansionMode::Deny, false, &cancel).await;

    assert!(matches!(report.outcome, TaskOutcome::Interrupted));
    assert_eq!(runtime.counters.turn_cancels.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.counters.interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.counters.allow_exits.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.counters.kills.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.counters.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dead_persistent_subprocess_reports_session_died_with_exit_and_stderr() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let runtime = DeadPersistentRuntime::new("echo 'fatal: auth failed' >&2; exit 42");
    let (result, _) = drive_task_result(
        &task,
        &runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    let report = result.expect("immediately-exited persistent session yields TaskOutcome::Blocked");
    assert!(
        matches!(
            &report.outcome,
            TaskOutcome::Blocked {
                cause: TaskCause::SessionDied(SessionDeath {
                    exit: Some(SessionExit {
                        end: SessionEnd::Code { code: 42 },
                        stderr_tail,
                    }),
                    ..
                })
            } if stderr_tail.iter().any(|line| line.contains("fatal: auth failed"))
        ),
        "{:?}",
        report.outcome
    );
}

#[tokio::test]
async fn stop_active_turn_not_stopped_still_releases_and_merges_release_error() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let started = Arc::new(Notify::new());
    let mut plan = SessionPlan::from_turns(vec![TurnStep {
        hang_until_cancel: true,
        on_stream_start: Some(Arc::clone(&started)),
        action: Box::new(|_, _, _| Box::pin(async move { Vec::new() })),
    }]);
    plan.ignore_interrupt = true;
    plan.fail_kill_not_closed = true;
    plan.fail_release = true;
    let runtime = ScriptedRuntime::new(vec![plan]);
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        started.notified().await;
        cancel_trigger.cancel();
    });
    let (result, _) =
        drive_task_result(&task, &*runtime, ScopeExpansionMode::Deny, false, &cancel).await;

    assert!(
        matches!(
            result,
            Err(TaskCycleError::NotStopped {
                release: Some(_),
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(runtime.counters.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn send_turn_error_kills_and_releases_session_before_returning() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let mut plan = SessionPlan::from_turns(Vec::new());
    plan.fail_first_send_turn = true;
    let runtime = ScriptedRuntime::new(vec![plan]);
    let (result, _) = drive_task_result(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(result, Err(TaskCycleError::Spawn { .. })),
        "{result:?}"
    );
    assert_eq!(runtime.counters.kills.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.counters.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn tiered_capabilities_degraded_with_emits_single_event_before_turn_1() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let plan = SessionPlan::from_turns(vec![TurnStep::of(|req, _| {
        Box::pin(async move {
            std::fs::write(req.cwd.join("a.txt"), "ok\n").unwrap();
            completed_turn("done")
        })
    })]);
    let minimum = Capabilities {
        run_tools: true,
        resume_session: true,
        skills: true,
        permission_profiles: true,
        fence: FenceLevel::ToolCalls,
        ..Capabilities::default()
    };
    let negotiated = Capabilities {
        skills: false,
        ..minimum
    };
    let runtime = ScriptedRuntime::with_tiered(vec![plan], minimum, Some(negotiated));
    let cancel = CancellationToken::new();
    let skills = [std::path::PathBuf::from("/tmp/requested-skill")];
    let (res, events) = drive_with(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &skills,
        &cancel,
    )
    .await;
    assert!(matches!(res.unwrap().outcome, TaskOutcome::Done));
    assert_single_no_skills_degradation(&events);
}

fn assert_single_no_skills_degradation(events: &[yunta_core::events::StoredEvent]) {
    let degraded: Vec<_> = events
        .iter()
        .filter_map(|e| match e.payload() {
            Some(EventPayload::Session(SessionEvent::CapabilityDegraded(p))) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(
        degraded.len(),
        1,
        "expected one degraded event: {degraded:?}"
    );
    assert_eq!(degraded[0].capability, Capability::Skills);
    assert_eq!(degraded[0].policy, PolicyApplied::Known(Policy::NoSkills));
    let opened = events
        .iter()
        .find_map(|e| match e.payload() {
            Some(EventPayload::Session(SessionEvent::Opened(p))) => Some(p),
            _ => None,
        })
        .expect("session opened event");
    assert!(!opened.capabilities.skills);
}

#[tokio::test]
async fn tiered_capabilities_fail_at_check_refuses_before_spending_tokens() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let minimum = Capabilities {
        run_tools: true,
        resume_session: true,
        permission_profiles: true,
        fence: FenceLevel::ToolCalls,
        ..Capabilities::default()
    };
    let negotiated = Capabilities {
        permission_profiles: false,
        ..minimum
    };
    let runtime = ScriptedRuntime::with_tiered(
        vec![SessionPlan::from_turns(Vec::new())],
        minimum,
        Some(negotiated),
    );
    let (result, _) = drive_task_result(
        &task,
        &*runtime,
        ScopeExpansionMode::Deny,
        false,
        &CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(result, Err(TaskCycleError::Spawn { .. })),
        "{result:?}"
    );
    assert_eq!(runtime.counters.turns_sent.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.counters.releases.load(Ordering::SeqCst), 1);
}
