//! What a question is sent with: how to answer, and one message that ends in the question.
//!
//! How to answer is prose, in `answering.md`, and never changes with the run. The message holds
//! the page about the run, what this person asked before about it, what they point at, and the
//! question last, where no text of the run can follow it.

use super::brief::{quoted, Brief};
use super::exchange::Exchange;

/// How a question about a run is answered.
pub(super) const ANSWERING: &str = include_str!("answering.md");

/// 12 exchanges: a conversation nobody has to repeat, at a few hundred words.
const EARLIER: usize = 12;

/// The message that asks the question of `asked`, with the exchanges before it, oldest first.
pub(super) fn message(brief: &Brief, earlier: &[&Exchange], asked: &Exchange) -> String {
    let mut message = format!("{}\n", brief.page);
    let told: Vec<&&Exchange> = earlier
        .iter()
        .skip(earlier.len().saturating_sub(EARLIER))
        .collect();
    if !told.is_empty() {
        message.push_str("## What this person asked before about the run\n");
        for exchange in told {
            message.push_str(&format!(
                "At “{}” they asked {} You answered {}\n",
                exchange.moment(),
                quoted(exchange.question()),
                answered(exchange),
            ));
        }
        message.push('\n');
    }
    if let Some(about) = asked.about() {
        let marker = brief.references.marker_of(&about.to);
        message.push_str(&format!(
            "The question is about {}{}.\n",
            quoted(&about.label),
            marker.map_or_else(String::new, |marker| format!(" {marker}")),
        ));
    }
    message.push_str(&format!("<question>\n{}\n</question>\n", asked.question()));
    message
}

fn answered(exchange: &Exchange) -> String {
    let said = exchange.said();
    match (&said.draft, said.text.is_empty()) {
        (Some(draft), _) => format!("{} and drafted {}", quoted(&said.text), quoted(draft)),
        (None, true) => "nothing: it ended before a word.".to_string(),
        (None, false) => quoted(&said.text),
    }
}
