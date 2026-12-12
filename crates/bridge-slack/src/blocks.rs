//! Slack Block Kit builders powered by `slack-blocks`.
//!
//! Renders `yunta-render` documents through `surco-markdown::chat(&doc, Limits::SLACK)`
//! into validated `slack_blocks::Block` payloads (markdown sections + option action
//! buttons + optional single-use `gate_link` URL button) alongside stripped plain-text
//! fallback strings for Slack notifications and screen readers.

use slack_blocks::blocks::{Actions, Section};
use slack_blocks::compose::text::Mrkdwn;
use slack_blocks::elems::Button;
use slack_blocks::Block;
use surco_markdown::{Limits, Message};
use url::Url;
use yunta_domain::document::Receipt;
use yunta_protocol::views::{DecisionView, RunView};

use crate::{SlackButton, SlackDecisionCard};

/// Maximum number of action buttons placed in one Slack `actions` block (`5` per Slack Block Kit spec).
const MAX_SLACK_BUTTONS_PER_ACTIONS_BLOCK: usize = 5;

/// Formats a [`DecisionView`] as a [`SlackDecisionCard`] with validated `slack-blocks`
/// Block Kit blocks, option buttons, optional single-use `gate_link` URL button, and
/// plain-text notification fallback.
#[must_use]
pub fn build_decision_card(decision: &DecisionView, gate_link: Option<&str>) -> SlackDecisionCard {
    let doc = yunta_render::plan::render_decision(decision);
    let rendered: Vec<Message> = surco_markdown::chat(&doc, Limits::SLACK);
    let markdown_body = rendered
        .first()
        .map(|m| m.markdown.clone())
        .unwrap_or_default();
    let plain_fallback = rendered
        .iter()
        .map(|m| m.plain.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut blocks: Vec<Block<'static>> = Vec::new();
    let mut messages: Vec<String> = Vec::new();
    for part in rendered {
        if !part.markdown.trim().is_empty() {
            blocks.push(Block::from(
                Section::builder()
                    .text(Mrkdwn::from(part.markdown.clone()))
                    .build(),
            ));
        }
        messages.push(part.markdown);
    }

    let buttons: Vec<SlackButton> = decision
        .menu
        .iter()
        .filter(|entry| entry.offered)
        .map(|entry| SlackButton {
            action_id: format!("yunta:decide:{}:{}", decision.id, entry.option),
            label: entry.option.to_string(),
            value: format!("{}:{}:{}", decision.run, decision.id, entry.option),
        })
        .collect();

    let mut action_buttons: Vec<Button<'static>> = buttons
        .iter()
        .map(|btn| {
            Button::builder()
                .text(btn.label.clone())
                .action_id(btn.action_id.clone())
                .value(btn.value.clone())
                .build()
        })
        .collect();

    if let Some(link) = gate_link.and_then(|raw| Url::parse(raw).ok()) {
        action_buttons.push(
            Button::builder()
                .text("Open in Yunta")
                .action_id(format!("yunta:gate_link:{}", decision.id))
                .url(link.to_string())
                .build(),
        );
    }

    for chunk in action_buttons.chunks(MAX_SLACK_BUTTONS_PER_ACTIONS_BLOCK) {
        let mut iter = chunk.iter().cloned();
        if let Some(first) = iter.next() {
            let mut builder = Actions::builder().element(first);
            for next in iter {
                builder = builder.element(next);
            }
            blocks.push(Block::from(builder.build()));
        }
    }

    SlackDecisionCard {
        decision_id: decision.id.clone(),
        markdown_body,
        plain_fallback,
        messages,
        buttons,
        blocks,
    }
}

/// Builds a single Markdown section Block Kit block.
#[must_use]
pub fn markdown_section_block(markdown: impl Into<String>) -> Block<'static> {
    Block::from(
        Section::builder()
            .text(Mrkdwn::from(markdown.into()))
            .build(),
    )
}

/// Builds validated Block Kit sections and plain fallback text for a run status update.
#[must_use]
pub fn build_run_status_blocks(run: &RunView) -> (String, Vec<Block<'static>>) {
    let doc = yunta_render::views::render_run_status(run);
    messages_to_blocks(surco_markdown::chat(&doc, Limits::SLACK))
}

/// Builds validated Block Kit sections and plain fallback text for a run [`Receipt`].
#[must_use]
pub fn build_receipt_blocks(receipt: &Receipt) -> (String, Vec<Block<'static>>) {
    let doc = yunta_render::views::render_receipt(receipt);
    messages_to_blocks(surco_markdown::chat(&doc, Limits::SLACK))
}

fn messages_to_blocks(rendered: Vec<Message>) -> (String, Vec<Block<'static>>) {
    let plain = rendered
        .iter()
        .map(|m| m.plain.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let blocks = rendered
        .into_iter()
        .filter(|m| !m.markdown.trim().is_empty())
        .map(|m| markdown_section_block(m.markdown))
        .collect();
    (plain, blocks)
}
