//! Tiered capability evaluation tests for `multi_turn_session`.

use std::sync::atomic::Ordering;

use tokio_util::sync::CancellationToken;
use yunta_core::events::{EventPayload, SessionEvent};
use yunta_core::port::{Policy, PolicyApplied};
use yunta_core::{Capabilities, Capability, FenceLevel};
use yunta_engine::{TaskCycleError, TaskOutcome};

use super::scripted::{drive_task_result, drive_with, ScriptedRuntime, SessionPlan, TurnStep};
use super::tools::{completed_turn, simple_task};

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
        yunta_core::ScopeExpansionMode::Deny,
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
        yunta_core::ScopeExpansionMode::Deny,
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
