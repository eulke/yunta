//! What a reviewer found, whole.

use yunta_domain::document::{Part, Passage};
use yunta_domain::id::FindingId;
use yunta_protocol::thread::ThreadEntryBody;
use yunta_protocol::views::FindingView;
use yunta_render::run_window::Quoted;

use super::entries;
use crate::run_window::{Evidence, Pointed};
use crate::views::run_window::paint::severity;
use crate::views::run_window::piece::{Does, NamedValue, Piece, Telling, Voice};

pub(super) fn finding(tell: &mut Telling, finding: &FindingView) {
    let settled = if finding.settled { " · settled" } else { "" };
    let (words, bad) = severity(finding.severity);
    let piece = Piece::Severity {
        severity: words.into(),
        bad,
        beside: format!("{}{settled}", finding.id).into(),
    };
    tell.put("severity", 0., piece);
    tell.say("summary", 8., Voice::Strong, finding.summary.clone());
    if let Some(detail) = &finding.detail {
        tell.say("detail", 8., Voice::Body, detail.clone());
    }
    if let Some(at) = &finding.location {
        let mut place = NamedValue::new("Where", at.clone()).mono();
        place.opens = where_it_is(tell, at);
        tell.values("where", 8., vec![place]);
    }
    if let Some(check) = &finding.proposed_criterion {
        let says = format!("It proposes to check: {check}");
        tell.say("check", 8., Voice::Soft, says);
    }
    if let Some(answer) = &finding.answer {
        tell.say("answer", 8., Voice::Soft, format!("Answered: {answer}"));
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

/// Opens the file of `at` at its line, when the run changed it.
fn where_it_is(tell: &Telling, at: &str) -> Option<Does> {
    let (path, line) = match at.rsplit_once(':') {
        Some((path, lines)) => {
            let first = lines.split('-').next().unwrap_or(lines);
            match first.parse::<u32>() {
                Ok(line) => (path, Some(line)),
                Err(_) => (at, None),
            }
        }
        None => (at, None),
    };
    let is_changed = entries(tell.screen).iter().any(|entry| match &entry.body {
        ThreadEntryBody::Changes { files, .. } => files.iter().any(|file| file.path == path),
        _ => false,
    });
    let part = Part::ChangedFile {
        path: path.to_string(),
    };
    let pointed = line.map(|line| Pointed {
        part,
        passage: Some(Passage {
            start: line,
            end: line,
        }),
        removed: false,
    });
    is_changed.then(|| {
        let file = Evidence::File {
            path: path.to_string(),
        };
        Does::Show(file, pointed)
    })
}
