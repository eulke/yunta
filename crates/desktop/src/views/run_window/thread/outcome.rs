//! What the run changed, how it ended and what followed it.

use yunta_domain::id::RunId;
use yunta_protocol::thread::{ChangedFile, ThreadEntryBody};
use yunta_render::run_window::evidence::short_commit;
use yunta_render::run_window::{changes_say, followed_says, opened_says, outcome_rows};

use super::{put_title, show, title, ENTRY};
use crate::run_window::{Evidence, RecordSection};
use crate::views::run_window::piece::{Does, NamedValue, Piece, Telling, Title};

pub(super) fn changes(tell: &mut Telling, files: &[ChangedFile]) {
    tell.card(ENTRY, |tell| {
        put_title(tell, title("Changes", changes_say(files)));
        for file in files {
            tell.press(
                &format!("file:{}", file.path),
                0.,
                Piece::File(file.clone()),
            );
        }
    });
}

pub(super) fn outcome(tell: &mut Telling, body: &ThreadEntryBody) {
    let ThreadEntryBody::Outcome {
        headline,
        pull_request,
        receipt,
        ..
    } = body
    else {
        return;
    };
    let opened = pull_request.as_ref();
    let beside = opened.map(opened_says);
    let its_receipt = || {
        let record = show(Evidence::Record(RecordSection::Receipt));
        ("Receipt".into(), record)
    };
    let values: Vec<NamedValue> = (outcome_rows(body).into_iter())
        .map(|(name, value)| {
            let is_commit = name == "Commit";
            let value = if is_commit {
                short_commit(&value)
            } else {
                value
            };
            let mut value = NamedValue::new(name, value);
            value.mono = matches!(name, "Commit" | "Branch");
            value.opens = opened
                .filter(|_| name == "Pull request")
                .map(|opened| Does::Browse(opened.url.clone()));
            value
        })
        .collect();
    tell.card(ENTRY, |tell| {
        put_title(
            tell,
            Title {
                link: receipt.as_ref().map(|_| its_receipt()),
                ..title(headline.clone(), beside.unwrap_or_default())
            },
        );
        tell.values("facts", 0., values);
    });
}

pub(super) fn followed_by(tell: &mut Telling, run: &RunId) {
    let piece = Piece::Link {
        label: followed_says(run).into(),
        does: Does::OpenRun(run.clone()),
    };
    tell.press("run", ENTRY, piece);
}
