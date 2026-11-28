//! The walk of the application opened in a repository set up: from its field, or its first
//! request where the field holds no run, and from each step the recordings open it on, which
//! stands over them there; every state it reaches held as `walked` holds it. The acts and the
//! readings a person waits on there are answered refused and failed too, deciding, stopping a
//! run, reading the workflows and collecting what runs left among them, so the screens that say
//! so are walked.

mod covered;
mod walked;

use yunta_core::OptionId;
use yunta_testkit_ui::home::Home;
use yunta_testkit_ui::recorded::Recordings;
use yunta_testkit_ui::walk::OpenedIn;
use yunta_ui::{Operation, Outcome};

/// On a deep stack: the recordings run the repository's cases, each driving a run whole
/// inside the test, which a debug build's futures make deeper than a test thread's stack.
/// The interface's rules and each terminal's layout hold the walk's states each on a thread
/// of its own.
#[test]
fn every_state_opened_in_a_repository_set_up_holds_and_lays_out_at_both_sizes() {
    yunta_testkit::on_a_deep_stack(|| async {
        let home = Home::built().await;
        let recordings = Recordings::made(&home, OpenedIn::SetUp).await;
        each_answered_refused_and_failed(&recordings, &home);
        walked::held_and_laid_out(&home, &recordings);
    });
}

/// The work a person waits on in a repository set up that the walk answers refused and
/// failed, beside what it came to where it was performed: deciding a run's gate, stopping a
/// run, reading the workflows and collecting what runs left, whose screens say each.
fn each_answered_refused_and_failed(recordings: &Recordings, home: &Home) {
    let waited_on = [
        Operation::Decide {
            run: home.deciding.run_id.clone(),
            option: OptionId::from("go"),
            words: None,
        },
        Operation::Cancel {
            run: home.parked.clone(),
        },
        Operation::ReadCatalog,
        Operation::Collect { dry_run: false },
    ];
    for operation in waited_on {
        let outcomes = recordings.of(&operation);
        let refused = outcomes
            .iter()
            .any(|came| matches!(came, Outcome::Refused(_)));
        let failed = outcomes
            .iter()
            .any(|came| matches!(came, Outcome::Failed(_)));
        assert!(
            refused && failed,
            "the walk answers {operation:?} refused: {refused}, failed: {failed}"
        );
    }
}
