//! Multi-turn contract behavior across every adapter subject.

use yunta_core::port::AgentEvent;

use super::cases::{fresh, script};
use super::subject::{Outcome, Played, Step, Subject};

fn assert_turn(played: &Played, opened: bool, expected_note: &str, expected_summary: &str) {
    let has_open = played
        .events
        .iter()
        .any(|e| matches!(e, AgentEvent::SessionOpened { .. }));
    assert_eq!(has_open, opened, "{:?}", played.events);
    assert!(
        played
            .events
            .iter()
            .any(|e| matches!(e, AgentEvent::Note { text } if text == expected_note)),
        "{:?}",
        played.events
    );
    assert!(
        matches!(
            played.events.last(),
            Some(AgentEvent::Completed { result }) if result.summary == expected_summary
        ),
        "{:?}",
        played.events
    );
}

/// One opened session executes multiple turns in order, emitting `SessionOpened`
/// on Turn 1 only and `Completed` at the end of each turn.
pub async fn a_session_takes_multiple_turns_in_order(subject: &dyn Subject) {
    let (dir, req) = fresh();
    let turn1 = script(
        vec![Step::Note("turn one".into())],
        Outcome::Completed("done one".into()),
    );
    let turn2 = script(
        vec![Step::Note("turn two".into())],
        Outcome::Completed("done two".into()),
    );
    let played = subject.play_turns(dir.path(), req, &[turn1, turn2]).await;
    assert_eq!(played.len(), 2, "{played:?}");
    assert_turn(&played[0], true, "turn one", "done one");
    assert_turn(&played[1], false, "turn two", "done two");
}
