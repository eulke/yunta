//! What a reviewer found, whole.

use yunta_domain::document::{Part, Passage};
use yunta_domain::id::FindingId;
use yunta_protocol::views::FindingView;
use yunta_render::run_window::evidence::{beside_a_finding, finding_adds, place_in_a_change};
use yunta_render::run_window::Quoted;

use super::entries;
use crate::run_window::{Evidence, Pointed};
use crate::views::run_window::paint::severity;
use crate::views::run_window::piece::{Does, NamedValue, Piece, Telling, Voice};

pub(super) fn finding(tell: &mut Telling, finding: &FindingView) {
    let (words, bad) = severity(finding.severity);
    let piece = Piece::Severity {
        severity: words.into(),
        bad,
        beside: beside_a_finding(finding).into(),
    };
    tell.put("severity", 0., piece);
    tell.say("summary", 8., Voice::Strong, finding.summary.clone());
    if let Some(detail) = &finding.detail {
        tell.say("detail", 8., Voice::Body, detail.clone());
    }
    if let Some(at) = &finding.location {
        let mut place = NamedValue::new("Where", at.clone()).mono();
        place.opens = where_it_is(tell, finding);
        tell.values("where", 8., vec![place]);
    }
    for (at, says) in finding_adds(finding).into_iter().enumerate() {
        tell.say(&format!("adds:{at}"), 8., Voice::Soft, says);
    }
    let Ok(id) = FindingId::parse(&finding.id) else {
        return;
    };
    let part = Part::Finding { id };
    tell.notes_on("notes", 8., &part, None);
    let place = Quoted {
        part,
        passage: None,
        document: None,
        removed: false,
        words: finding.summary.clone(),
    };
    tell.acts("acts", 10., place);
}

/// Opens the file `finding` is in at its first line, when the run changed it.
fn where_it_is(tell: &Telling, finding: &FindingView) -> Option<Does> {
    let (path, lines) = place_in_a_change(entries(tell.screen), finding)?;
    let path = path.to_string();
    let pointed = lines.map(|lines| Pointed {
        part: Part::ChangedFile { path: path.clone() },
        passage: Some(Passage {
            start: lines.start,
            end: lines.start,
        }),
        removed: false,
    });
    Some(Does::Show(Evidence::File { path }, pointed))
}
