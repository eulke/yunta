//! What a person asked about a run and what they were told, as `yunta ask` and an MCP client
//! read it: the question, the answer with its sources, and what it cost.
//!
//! An answer is text and inline code. Nothing else in it is read as markup, so what a run says
//! about itself cannot draw a link or a heading here.

use surco_core::{Block, Document, RichText, WrapMode};
use surco_tokens::{Tone, TypeRole};
use yunta_protocol::side_chat::{ExchangeState, SideChat, SideChatExchange, SideChatSpent};

use crate::blocks::{list_block, note, problem_callout, prose, section, titled_doc};

/// Says what a chat is for before anybody asked.
const WHAT_IT_IS: &str = "Ask what it's doing, why, or what comes next. This chat reads the run \
                          and can't change it. Only you see it.";

/// Renders everything the reader asked about a run, under the moment of the run it was asked at,
/// with what they could ask next.
#[must_use]
pub fn render_side_chat(chat: &SideChat) -> Document {
    let mut doc = titled_doc("Your questions about this run");
    if chat.exchanges.is_empty() {
        doc = doc.with(prose(WHAT_IT_IS));
    }
    for asked_together in chat.exchanges.chunk_by(|a, b| a.moment == b.moment) {
        let moment = asked_together
            .first()
            .map_or("", |exchange| exchange.moment.as_str());
        let exchanges = asked_together.iter().flat_map(|exchange| {
            let question = match &exchange.about {
                Some(about) => format!("{} · {}", about.label, exchange.question),
                None => exchange.question.clone(),
            };
            std::iter::once(paragraph(RichText::toned(Tone::Strong, question)))
                .chain(answer_blocks(exchange))
        });
        doc = doc.with(section(moment, exchanges.collect()));
    }
    if !chat.suggestions.is_empty() {
        doc = doc.with(section(
            "You could ask",
            vec![list_block(false, chat.suggestions.clone())],
        ));
    }
    if let Some(closed) = &chat.unavailable {
        doc = doc.with(problem_callout(&closed.message, Some(&closed.fix)));
    }
    with_what_it_cost(doc, chat)
}

/// Renders the answer to one question, as far as it goes.
#[must_use]
pub fn render_side_answer(chat: &SideChat, exchange: &SideChatExchange) -> Document {
    let answer = answer_blocks(exchange)
        .into_iter()
        .fold(Document::new(), Document::with);
    with_what_it_cost(answer, chat)
}

fn with_what_it_cost(doc: Document, chat: &SideChat) -> Document {
    match &chat.answered_by {
        Some(answers) => doc.with(note(what_it_cost(answers, &chat.spent))),
        None => doc,
    }
}

/// `haiku · about $0.01, outside the run's budget`.
fn what_it_cost(answers: &str, spent: &SideChatSpent) -> String {
    /// One cent: a chat that cost less still cost something.
    const LEAST_SHOWN: f64 = 0.01;
    let cost = match spent.cost_usd {
        _ if spent.weighted_tokens == 0 => String::new(),
        Some(usd) => format!("about ${:.2}, ", usd.max(LEAST_SHOWN)),
        None if spent.weighted_tokens < 1_000 => format!("{} tokens, ", spent.weighted_tokens),
        None => format!("{}k tokens, ", spent.weighted_tokens / 1_000),
    };
    format!("{answers} · {cost}outside the run's budget")
}

fn answer_blocks(exchange: &SideChatExchange) -> Vec<Block> {
    let mut blocks: Vec<Block> = exchange
        .answer
        .split("\n\n")
        .map(str::trim)
        .filter(|words| !words.is_empty())
        .map(|words| paragraph(with_inline_code(words)))
        .collect();
    match &exchange.state {
        ExchangeState::Answering {
            reading: Some(what),
        } => blocks.push(note(format!("Reading {what}"))),
        ExchangeState::Answering { reading: None } if blocks.is_empty() => {
            blocks.push(note("Thinking"));
        }
        ExchangeState::Answering { reading: None } | ExchangeState::Answered => {}
        ExchangeState::Stopped => blocks.push(note("You stopped it.")),
        ExchangeState::Failed { reason, fix } => blocks.push(problem_callout(reason, Some(fix))),
    }
    if !exchange.cites.is_empty() {
        let sources: Vec<&str> = exchange.cites.iter().map(|c| c.label.as_str()).collect();
        blocks.push(note(format!("From {}", sources.join(" · "))));
    }
    if let Some(draft) = &exchange.draft {
        blocks.push(note("Nothing was sent. You could send:"));
        blocks.push(prose(draft));
    }
    blocks
}

fn paragraph(content: RichText) -> Block {
    Block::Paragraph {
        role: TypeRole::Body,
        wrap: WrapMode::Wrap,
        content,
    }
}

/// What stands between two backticks is code. A backtick without its pair is a backtick.
fn with_inline_code(words: &str) -> RichText {
    let mut text = RichText::new();
    let mut rest = words;
    while let Some((before, code, after)) = rest.split_once('`').and_then(|(before, opened)| {
        let (code, after) = opened.split_once('`')?;
        Some((before, code, after))
    }) {
        text = text.push_plain(before).push_code(code);
        rest = after;
    }
    text.push_plain(rest)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use serde_json::{json, Value};
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;

    use super::*;

    fn chat(state: Value, spent: Value) -> SideChat {
        serde_json::from_value(json!({
            "run": "01J00000000000000000000009", "answered_by": "haiku", "mark": "1",
            "exchanges": [
                { "id": 1, "asked_at": 1_767_225_600_000_i64, "moment": "Planning",
                  "question": "What is it doing?", "state": { "kind": "answered" },
                  "answer": "Reading `retry.rs`.", "cites": [] },
                { "id": 2, "asked_at": 1_767_225_660_000_i64, "moment": "The plan is ready for you",
                  "question": "Add a test", "state": state,
                  "about": { "label": "src/retry.rs:8",
                             "to": { "kind": "file", "path": "src/retry.rs" } },
                  "answer": "I only answer here. One ` stays.\n\nSee [x](http://y).",
                  "cites": [{ "label": "plan/cap", "to": { "kind": "record" } }],
                  "draft": "Add a test for attempt 0." },
            ],
            "suggestions": ["What am I approving?"], "spent": spent,
        }))
        .unwrap()
    }

    fn drawn(page: &Document) -> String {
        let (theme, plain) = (Theme::dark(), ColorDepth::Plain);
        Terminal::new(100, theme, plain, GlyphSet::Unicode, false).draw(page)
    }

    /// A chat reads as it was asked: each question under the run's moment, with the place it is
    /// about, its sources, what the person could send and what it cost. The words of an answer
    /// are text and inline code, so a link in one stays the characters it is.
    ///
    /// Reached by: `crates/protocol/src/side_chat.rs`
    #[test]
    fn a_chat_reads_question_answer_sources_draft_and_cost() {
        let answered = chat(
            json!({ "kind": "answered" }),
            json!({ "weighted_tokens": 9_000, "cost_usd": 0.004 }),
        );
        let page = drawn(&render_side_chat(&answered));
        let mut from = 0;
        for words in [
            "Planning",
            "What is it doing?",
            "The plan is ready for you",
            "src/retry.rs:8 · Add a test",
            "One ` stays.",
            "See [x](http://y).",
            "From plan/cap",
            "Nothing was sent. You could send:",
            "Add a test for attempt 0.",
            "What am I approving?",
            "haiku · about $0.01, outside the run's budget",
        ] {
            let at = page.get(from..).unwrap().find(words);
            from += at.unwrap_or_else(|| panic!("`{words}` is not next in:\n{page}"));
        }
        let code = surco_markdown::page(&render_side_chat(&answered));
        assert!(code.contains("`retry.rs`"), "{code}");
    }

    /// An answer says what it is doing while nobody can read it yet, and why it has no end.
    #[test]
    fn an_answer_says_how_it_goes() {
        let free = json!({ "weighted_tokens": 0 });
        let dear = json!({ "weighted_tokens": 12_400 });
        for (state, spent, words) in [
            (
                json!({ "kind": "answering", "reading": "the diff" }),
                &free,
                "Reading the diff",
            ),
            (json!({ "kind": "stopped" }), &dear, "You stopped it."),
            (
                json!({ "kind": "failed", "reason": "It took too long.", "fix": "Ask it again." }),
                &dear,
                "fix: Ask it again.",
            ),
        ] {
            let chat = chat(state, spent.clone());
            let page = drawn(&render_side_answer(&chat, chat.exchanges.last().unwrap()));
            assert!(page.contains(words), "{page}");
            let cost = if spent == &free {
                "haiku · outside the run's budget"
            } else {
                "haiku · 12k tokens, outside the run's budget"
            };
            assert!(page.contains(cost), "{page}");
        }
    }
}
