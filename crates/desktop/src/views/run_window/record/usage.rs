//! What the run spent, against its limit and by session.

use yunta_protocol::views::RunView;
use yunta_render::run_window::record::{
    spent_by_session, usage_facts, Spent, OUTPUT_COUNTS_REASONING, UNCERTAIN,
};

use super::named;
use crate::views::run_window::evidence::Desk;
use crate::views::run_window::piece::{Does, Telling, Voice, SECTION};
use crate::workspace::DesktopStore;

/// Whether the policy of this machine shows what tokens cost, `None` until it is read.
pub(in crate::views::run_window) fn shows_prices(store: &DesktopStore) -> Option<bool> {
    if store.health_policy_off.is_some() {
        return Some(false);
    }
    let summary = store.metrics_summary.as_ref();
    summary.map(|summary| summary.economics.is_some())
}

pub(super) fn usage(tell: &mut Telling, desk: &mut Desk, run: &RunView) {
    let facts = usage_facts(run, shows_prices(desk.store));
    tell.values("facts", 12., named(facts));
    let sessions = spent_by_session(run);
    if sessions.iter().any(Spent::is_uncertain) {
        tell.say("uncertain", 8., Voice::Caution, UNCERTAIN);
    }
    let compare = ("Compare in Health".into(), Does::CompareInHealth);
    tell.buttons("health", 10., vec![compare]);
    if sessions.is_empty() {
        return;
    }
    tell.heading("sessions", SECTION, "By session");
    tell.say("sessions/say", 4., Voice::Soft, OUTPUT_COUNTS_REASONING);
    for spent in &sessions {
        one_session(tell, spent);
    }
}

/// The counts of one session, under its name. They are lines and not a table: the pane is narrow,
/// and a table of fourteen columns would scroll sideways.
fn one_session(tell: &mut Telling, spent: &Spent) {
    let name = format!("session:{}", spent.session.id);
    tell.say(&name, 12., Voice::Strong, spent.title());
    for (at, says) in spent.lines().into_iter().enumerate() {
        tell.say(&format!("{name}/{at}"), 2., Voice::Soft, says);
    }
}
