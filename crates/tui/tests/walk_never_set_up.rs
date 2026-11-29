//! The walk of the application opened in a repository never set up: from its setup, and from
//! each step the recordings open it on, which stands over it there; every state it reaches
//! held as `walked` holds it.

mod covered;
mod walked;

use yunta_testkit_ui::home::Home;
use yunta_testkit_ui::recorded::Recordings;
use yunta_testkit_ui::walk::OpenedIn;

/// On a deep stack: the recordings run the repository's cases, each driving a run whole
/// inside the test, which a debug build's futures make deeper than a test thread's stack.
/// The interface's rules and each terminal's layout hold the walk's states each on a thread
/// of its own.
#[test]
fn every_state_opened_in_a_repository_never_set_up_holds_and_lays_out_at_both_sizes() {
    yunta_testkit::on_a_deep_stack(|| async {
        let home = Home::built().await;
        let recordings = Recordings::made(&home, OpenedIn::NeverSetUp).await;
        walked::held_and_laid_out(&home, &recordings);
    });
}
