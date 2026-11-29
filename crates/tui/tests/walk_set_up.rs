//! The walk of the application opened in a repository set up: from its field, or its first
//! request where the field holds no run, and from each step the recordings open it on, which
//! stands over them there; every state it reaches held as `walked` holds it. The acts and the
//! readings a person waits on there are answered refused and failed too, deciding, stopping a
//! run, reading the workflows and collecting what runs left among them, so the screens that say
//! so are walked; and the acts that hand a run to a detached engine, starting, resuming,
//! deciding and answering, are answered done as well, as they come to where the hand-off
//! works.

mod covered;
mod walked;

use std::collections::HashMap;
use std::path::PathBuf;

use yunta_api::RunRequest;
use yunta_core::{NodeId, OptionId};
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
        each_handed_on_answered_done(&recordings, &home);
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

/// The acts that hand a run to a detached engine, each answered in a repository set up as it
/// comes to where the hand-off works, the run handed on, beside how it comes to refused and
/// failed: starting a run, resuming one, deciding a gate and answering a round.
fn each_handed_on_answered_done(recordings: &Recordings, home: &Home) {
    let start = RunRequest {
        workflow: PathBuf::from("greet"),
        inputs: HashMap::new(),
        mode: None,
        adapter: None,
        hermetic: false,
    };
    let handing_on = [
        Operation::Start { request: start },
        Operation::Decide {
            run: home.deciding.run_id.clone(),
            option: OptionId::from("go"),
            words: None,
        },
        Operation::Answer {
            run: home.asking.run_id.clone(),
            node: NodeId::from("ask"),
            answers: Vec::new(),
        },
        Operation::Resume {
            run: home.parked.clone(),
        },
    ];
    for operation in handing_on {
        let outcomes = recordings.of(&operation);
        let done = outcomes.iter().any(|came| {
            matches!(
                came,
                Outcome::Started { .. }
                    | Outcome::Resumed { .. }
                    | Outcome::Decided { .. }
                    | Outcome::Answered { .. }
            )
        });
        let refused = outcomes
            .iter()
            .any(|came| matches!(came, Outcome::Refused(_)));
        let failed = outcomes
            .iter()
            .any(|came| matches!(came, Outcome::Failed(_)));
        assert!(
            done && refused && failed,
            "the walk answers {operation:?} done: {done}, refused: {refused}, failed: {failed}"
        );
    }
}
