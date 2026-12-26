//! Where the run works, what it may touch, and who controls it.

use gpui::SharedString;
use yunta_domain::id::Timestamp;
use yunta_protocol::views::RunView;
use yunta_render::run_window::record::details_facts;
use yunta_render::run_window::WritingBox;

use super::named;
use crate::views::run_window::piece::{Does, Telling};

pub(super) fn details(tell: &mut Telling, run: &RunView) {
    let facts = details_facts(run, only_reads(tell));
    tell.values("facts", 12., named(facts));
    let copy = Does::Copy(run.id.to_string());
    tell.buttons("copy", 10., vec![("Copy run id".into(), copy)]);
    if let Some(target) = &run.target {
        let paths = |paths: &[String]| -> Vec<SharedString> {
            paths.iter().map(|path| path.clone().into()).collect()
        };
        let protected = paths(&target.protected_paths);
        tell.items("protected", "Protected paths", protected, true);
        let conditions = paths(&target.delivery_conditions);
        tell.items("conditions", "Delivery conditions", conditions, false);
    }
    audited(tell, run);
}

/// Whether the box of the window takes nothing from the reader.
fn only_reads(tell: &Telling) -> bool {
    // The clock moves what the box says, never whether there is one.
    let now = Timestamp::from_millis(0);
    matches!(tell.screen.window.writing_box(now), WritingBox::ReadOnly(_))
}

/// What the run changed and what it was refused, as the audit saw it.
pub(super) fn audited(tell: &mut Telling, run: &RunView) {
    let Some(target) = &run.target else {
        return;
    };
    let said = |paths: &[String]| -> Vec<SharedString> {
        paths.iter().map(|path| path.clone().into()).collect()
    };
    let changed = said(&target.changed_paths);
    tell.items("audited", "Paths it audited", changed, true);
    let rejected = said(&target.rejected_paths);
    tell.items("rejected", "Attempts it rejected", rejected, true);
}
