//! Slack Block Kit builders powered by `slack-blocks`.
//!
//! Renders `yunta-render` documents through `surco-markdown::chat(&doc, Limits::SLACK)`
//! into validated `slack_blocks::Block` payloads (markdown sections + option action
//! buttons + optional bookmarkable `review_link` URL button) alongside stripped plain-text
//! fallback strings for Slack notifications and screen readers.

use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::{json, Value};
use slack_blocks::blocks::{Actions, Section};
use slack_blocks::compose::text::Mrkdwn;
use slack_blocks::elems::Button;
use slack_blocks::Block;
use surco_markdown::{Limits, Message};
use url::Url;
use yunta_bridge::domain::document::Receipt;
use yunta_bridge::domain::id::OptionId;
use yunta_bridge::domain::model::ModelPick;
use yunta_bridge::links;
use yunta_bridge::protocol::views::{DecisionMenuEntry, DecisionView, RunView};
use yunta_bridge::render::plan::limit_to_raise;

use crate::{SlackButton, SlackDecisionCard, SLACK_TEXT_LIMIT};

/// Maximum number of action buttons placed in one Slack `actions` block (`5` per Slack Block Kit spec).
const MAX_SLACK_BUTTONS_PER_ACTIONS_BLOCK: usize = 5;

/// Strict character ceiling for Slack modal titles and action button labels (`24` characters per Slack Block Kit modal title budget).
pub const SLACK_LABEL_MAX_CHARS: usize = 24;

/// Block ID for the optional confirmation note input on the Slack confirmation modal,
/// also used as the target key for Block Kit `view_submission` validation errors.
pub const SLACK_CONFIRM_NOTE_BLOCK_ID: &str = "yunta_confirm_note";

/// Action ID for the optional confirmation note text input on the Slack confirmation modal.
pub const SLACK_CONFIRM_NOTE_ACTION_ID: &str = "yunta_confirm_note_input";

/// What the action of a button that only opens a page starts with. Slack tells the bridge of the
/// tap all the same, and there is nothing to do about it.
pub(crate) const SLACK_LINK_ACTION: &str = "yunta:open:";

/// Length of the ASCII ellipsis suffix (`"..."`) used when truncating Slack labels.
const SLACK_ELLIPSIS_CHARS: usize = 3;

/// Truncates a Slack modal title or button label to at most `max_chars` Unicode characters,
/// collapsing internal whitespace so Block Kit payload validation always succeeds.
#[must_use]
pub fn truncate_slack_label(raw: &str, max_chars: usize) -> String {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = normalized.chars().count();
    if count <= max_chars {
        return normalized;
    }
    if max_chars <= SLACK_ELLIPSIS_CHARS {
        return normalized.chars().take(max_chars).collect();
    }
    let keep = max_chars - SLACK_ELLIPSIS_CHARS;
    let mut out: String = normalized.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Returns the ordered list of canonical Web Desk review place keys for a
/// [`DecisionView`] (`overview`, `step:<id>`, `file:<path>`, `choices`,
/// `left_out`, `risks`, `findings`, `questions`) matching `buildDecisionPlaces`
/// in the Web Desk so shared actor `openedPlaces` counts match across Web and Slack.
#[must_use]
pub fn decision_review_places(decision: &DecisionView) -> Vec<String> {
    let mut places = vec!["overview".to_string()];
    if let Some(plan) = &decision.plan {
        for step in &plan.steps {
            places.push(format!("step:{}", step.id));
        }
    }
    for path in decision.diff_files.keys() {
        places.push(format!("file:{path}"));
    }
    if let Some(plan) = &decision.plan {
        if !plan.choices.is_empty() {
            places.push("choices".to_string());
        }
        if !plan.limits.left_out.is_empty() {
            places.push("left_out".to_string());
        }
        if !plan.risks.is_empty() {
            places.push("risks".to_string());
        }
    }
    if !decision.findings.is_empty() {
        places.push("findings".to_string());
    }
    if decision
        .questions
        .as_ref()
        .is_some_and(|q| !q.questions.is_empty())
    {
        places.push("questions".to_string());
    }
    places
}

fn decision_without_operation_inputs(decision: &DecisionView) -> Cow<'_, DecisionView> {
    if decision.operation_inputs.is_empty() {
        Cow::Borrowed(decision)
    } else {
        let mut sanitized = decision.clone();
        sanitized.operation_inputs.clear();
        Cow::Owned(sanitized)
    }
}

/// Formats a [`DecisionView`] as a [`SlackDecisionCard`] with validated `slack-blocks`
/// Block Kit blocks, option buttons (bounded to 24 characters), optional bookmarkable
/// `review_link` URL button, and plain-text notification fallback.
#[must_use]
pub fn build_decision_card(decision: &DecisionView, gate_link: Option<&str>) -> SlackDecisionCard {
    let mut brief = yunta_bridge::render::plan::review_brief(decision);
    // What a plan or a review quotes is never a mention or a link of the chat.
    let lines = brief.plan.iter_mut().chain(&mut brief.attention);
    let lines = lines.chain(&mut brief.approval);
    for line in lines.chain(&mut brief.choices).chain([&mut brief.question]) {
        *line = escape_slack_text(line);
    }
    let doc = brief.document(decision);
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

    let answers = decision
        .menu
        .iter()
        .filter(|entry| decision.open && entry.offered && !brief.needs_answers);
    let buttons: Vec<SlackButton> = answers
        .flat_map(|entry| answer_buttons(decision, entry))
        .collect();

    let mut action_buttons: Vec<Button<'static>> = buttons.iter().map(answer_button).collect();

    if let Some(link) = gate_link.and_then(|raw| Url::parse(raw).ok()) {
        let anchor_value = link
            .query_pairs()
            .find(|(k, _)| k == "place")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| "overview".to_string());
        action_buttons.push(
            Button::builder()
                .text(truncate_slack_label("Open in Yunta", SLACK_LABEL_MAX_CHARS))
                .action_id(format!("yunta:gate_link:{}", decision.id))
                .value(format!("{}:{anchor_value}", decision.run))
                .url(link.to_string())
                .build(),
        );
    }

    blocks.extend(rows_of_buttons(&action_buttons));

    SlackDecisionCard {
        decision_id: decision.id.clone(),
        markdown_body,
        plain_fallback,
        messages,
        buttons,
        blocks,
    }
}

/// The buttons that answer `decision` with `entry`: one, or one for each amount it can grant.
fn answer_buttons(decision: &DecisionView, entry: &DecisionMenuEntry) -> Vec<SlackButton> {
    let button = |label: &str, amount: Option<&str>| {
        let chosen = amount
            .map(|amount| format!(":{amount}"))
            .unwrap_or_default();
        let answer = format!("{}:{}{chosen}", decision.id, entry.option);
        SlackButton {
            action_id: format!("yunta:decide:{answer}"),
            label: truncate_slack_label(label, SLACK_LABEL_MAX_CHARS),
            value: format!("{}:{answer}", decision.run),
        }
    };
    let choices = entry.grant.iter().flat_map(|grant| &grant.choices);
    let amounts: Vec<SlackButton> = choices
        .map(|choice| button(&format!("Grant {}", choice.amount), Some(&choice.amount)))
        .collect();
    if amounts.is_empty() {
        vec![button(&entry.label, None)]
    } else {
        amounts
    }
}

fn answer_button(button: &SlackButton) -> Button<'static> {
    Button::builder()
        .text(button.label.clone())
        .action_id(button.action_id.clone())
        .value(button.value.clone())
        .build()
}

/// `buttons` in as many actions blocks as Slack needs to hold them.
fn rows_of_buttons(buttons: &[Button<'static>]) -> Vec<Block<'static>> {
    let rows = buttons.chunks(MAX_SLACK_BUTTONS_PER_ACTIONS_BLOCK);
    rows.filter_map(|row| {
        let (first, others) = row.split_first()?;
        let row = Actions::builder().element(first.clone());
        let row = others
            .iter()
            .cloned()
            .fold(row, |row, next| row.element(next));
        Some(Block::from(row.build()))
    })
    .collect()
}

/// Whether the dialog of `option` has a field for a note. A grant has none: it takes its text as the
/// amount, which the person already picked.
pub(crate) fn takes_a_note(decision: &DecisionView, option: &OptionId) -> bool {
    let mut menu = decision.menu.iter();
    !menu.any(|entry| entry.option == *option && entry.grant.is_some())
}

/// Builds the 2-step Slack Block Kit confirmation modal for `option`, obeying
/// the strict 24-character title budget and disclosing consequence routing,
/// accepted major/blocking findings, note destinations, `reviewRev`, and
/// shared actor `openedPlaces` progress. A retry with another `model` says which one.
#[must_use]
pub fn build_confirmation_modal(
    decision: &DecisionView,
    option: &OptionId,
    model: Option<&ModelPick>,
    review_rev: u64,
    opened_places: &BTreeSet<String>,
    private_metadata: &str,
) -> Value {
    let all_places = decision_review_places(decision);
    let unopened_places: Vec<String> = all_places
        .iter()
        .filter(|place| !opened_places.contains(place.as_str()))
        .cloned()
        .collect();
    let opened_count = all_places.len().saturating_sub(unopened_places.len());
    let total_places = all_places.len();

    let decision_for_slack = decision_without_operation_inputs(decision);
    let mut consequences = decision_for_slack
        .menu
        .iter()
        .enumerate()
        .find(|(_, entry)| &entry.option == option)
        .map(|(idx, entry)| {
            yunta_bridge::render::plan::format_confirm_consequences(
                idx + 1,
                entry,
                decision_for_slack.as_ref(),
                None,
                &unopened_places,
            )
        })
        .unwrap_or_else(|| vec![format!("Select option `{option}`.")]);
    consequences.extend(model.map(|model| format!("Goes on with the model `{model}`.")));

    let note_count = decision.notes.len();
    let note_noun = if note_count == 1 { "note" } else { "notes" };
    let summary_text = format!(
        "*Decision:* `{}` · *Option:* `{option}`\n*Reviewed places:* {opened_count}/{total_places} · *Review revision:* r{review_rev} ({note_count} {note_noun})",
        decision.node,
    );

    // Isolate mandatory risk/coverage disclosures (accepted major/blocking findings
    // and unopened places) in dedicated block(s) BEFORE verbose per-note routing and
    // per-note proof warnings so long note/proof lists can never truncate mandatory
    // disclosures past Slack's 3,000-character section block ceiling.
    let mut consequence_lines = Vec::new();
    let mut mandatory_disclosure_lines = Vec::new();
    let mut note_routing_lines = Vec::new();
    for line in &consequences {
        let lower = line.to_ascii_lowercase();
        let trimmed = lower.trim_start();
        if trimmed.starts_with("accepts ") || trimmed.starts_with("unopened place") {
            mandatory_disclosure_lines.push(line.as_str());
        } else if (trimmed.starts_with("note ") && line.contains("->"))
            || trimmed.starts_with("warning: builder cannot edit proof files")
            || lower.contains("note #")
            || lower.contains("notes go to")
            || lower.contains("note goes to")
        {
            note_routing_lines.push(line.as_str());
        } else {
            consequence_lines.push(line.as_str());
        }
    }
    if consequence_lines.is_empty() && mandatory_disclosure_lines.is_empty() {
        consequence_lines.push("Confirming records this decision immediately.");
    }

    let mut mandatory_md = String::from("*Consequences before commit:*\n");
    for line in &consequence_lines {
        mandatory_md.push_str("• ");
        mandatory_md.push_str(&escape_slack_text(line));
        mandatory_md.push('\n');
    }
    for line in &mandatory_disclosure_lines {
        mandatory_md.push_str("• ");
        mandatory_md.push_str(&escape_slack_text(line));
        mandatory_md.push('\n');
    }
    truncate_mrkdwn_block(&mut mandatory_md);

    let mut modal_blocks = vec![
        json!({
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": summary_text,
            }
        }),
        json!({
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": mandatory_md,
            }
        }),
    ];

    if !note_routing_lines.is_empty() {
        let mut notes_md = String::from("*Note routing:*\n");
        for line in note_routing_lines {
            notes_md.push_str("• ");
            notes_md.push_str(line);
            notes_md.push('\n');
        }
        truncate_mrkdwn_block(&mut notes_md);
        modal_blocks.push(json!({
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": notes_md,
            }
        }));
    }

    let note = json!({
        "type": "input",
        "block_id": SLACK_CONFIRM_NOTE_BLOCK_ID,
        "optional": true,
        "label": {
            "type": "plain_text",
            "text": "Optional note",
        },
        "element": {
            "type": "plain_text_input",
            "action_id": SLACK_CONFIRM_NOTE_ACTION_ID,
            "placeholder": {
                "type": "plain_text",
                "text": "Add an optional comment for this decision",
            }
        }
    });
    modal_blocks.extend(takes_a_note(decision, option).then_some(note));

    let title_text = truncate_slack_label(&format!("Confirm: {option}"), SLACK_LABEL_MAX_CHARS);
    let submit_text = truncate_slack_label("Confirm decision", SLACK_LABEL_MAX_CHARS);
    let close_text = truncate_slack_label("Cancel", SLACK_LABEL_MAX_CHARS);

    json!({
        "type": "modal",
        "callback_id": "yunta:confirm",
        "title": {
            "type": "plain_text",
            "text": title_text,
        },
        "submit": {
            "type": "plain_text",
            "text": submit_text,
        },
        "close": {
            "type": "plain_text",
            "text": close_text,
        },
        "private_metadata": private_metadata,
        "blocks": modal_blocks,
    })
}

/// `raw` as text Slack shows as written. Slack reads `&`, `<` and `>` as its own marks, and with
/// them a name would call a channel or open a link.
pub(crate) fn escape_slack_text(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The dialog of an answer once the engine recorded it: each of `lines` it applied, and nothing
/// left to submit.
pub(crate) fn build_applied_modal(lines: &[String]) -> Value {
    let lines: Vec<_> = lines.iter().map(|line| as_written(line)).collect();
    modal_to_close("Decision recorded", &lines)
}

/// A dialog that has no field, once its answer was not taken: `why` on top of what it shows, to
/// confirm it `again`, or `why` alone when that dialog can no longer be confirmed.
pub(crate) fn build_refused_modal(again: Option<&Value>, why: &str) -> Value {
    let why = as_written(why);
    let Some(dialog) = again else {
        return modal_to_close("Decision not recorded", &[why]);
    };
    let mut dialog = dialog.clone();
    if let Some(blocks) = dialog.get_mut("blocks").and_then(Value::as_array_mut) {
        blocks.insert(0, json!(why));
    }
    dialog
}

/// A dialog that shows `blocks` and leaves nothing to submit.
fn modal_to_close(title: &str, blocks: &[Block<'static>]) -> Value {
    json!({
        "type": "modal",
        "title": { "type": "plain_text", "text": title },
        "close": { "type": "plain_text", "text": "Close" },
        "blocks": blocks,
    })
}

/// A block that shows `line` as it is written, cut to what one takes.
fn as_written(line: &str) -> Block<'static> {
    let mut line = escape_slack_text(line);
    truncate_mrkdwn_block(&mut line);
    markdown_section_block(line)
}

/// Cuts `md` to what one block of Slack takes.
pub(crate) fn truncate_mrkdwn_block(md: &mut String) {
    if md.len() > SLACK_TEXT_LIMIT {
        let mut end = SLACK_TEXT_LIMIT.saturating_sub(SLACK_ELLIPSIS_CHARS);
        while end > 0 && !md.is_char_boundary(end) {
            end -= 1;
        }
        md.truncate(end);
        md.push_str("...");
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

/// The message that says how `run` goes, and its plain text: what was asked for, what it does, what
/// it used of its limit, and the buttons that open it and raise the limit in Yunta. `asks` is the
/// decision it waits for: at a limit, its amounts are buttons too, which open the window that
/// confirms any answer. Without a `public_url` there is nowhere to open.
#[must_use]
pub fn build_run_message(
    run: &RunView,
    asks: Option<&DecisionView>,
    public_url: Option<&str>,
) -> (String, Vec<Block<'static>>) {
    let doc = yunta_bridge::render::views::render_run_in_brief(run, asks);
    let (mut plain, mut blocks) = messages_to_blocks(surco_markdown::chat(&doc, Limits::SLACK));

    let at_limit = asks.filter(|decision| decision.open && limit_to_raise(decision).is_some());
    let amounts = at_limit.iter().flat_map(|decision| {
        let grants = decision.menu.iter();
        let grants = grants.filter(|entry| entry.offered && entry.grant.is_some());
        grants.flat_map(|entry| answer_buttons(decision, entry))
    });
    let mut buttons: Vec<Button<'static>> = amounts.map(|amount| answer_button(&amount)).collect();
    let link = |id: &str, label: &str, url: &str| {
        Button::builder()
            .text(label.to_owned())
            .action_id(format!("{SLACK_LINK_ACTION}{id}:{}", run.id))
            .url(url.to_owned())
            .build()
    };
    if let Some(url) = public_url.and_then(|base| links::run(base, &run.id).ok()) {
        buttons.push(link("run", "Open run", &url));
        plain = format!("Open run {url}\n{plain}");
    }
    let limited = run
        .usage
        .meter
        .as_ref()
        .is_some_and(|m| m.percent.is_some());
    let raise = public_url.filter(|_| run.status.is_live() && limited);
    if let Some(url) = raise.and_then(|base| links::raise_limit(base, &run.id).ok()) {
        buttons.push(link("limit", "Raise the limit", &url));
    }
    blocks.extend(rows_of_buttons(&buttons));
    (plain, blocks)
}

/// Builds validated Block Kit sections and plain fallback text for a run [`Receipt`].
#[must_use]
pub fn build_receipt_blocks(receipt: &Receipt) -> (String, Vec<Block<'static>>) {
    let doc = yunta_bridge::render::views::render_receipt(receipt);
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

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use yunta_bridge::domain::document::{FindingSeverity, Part};
    use yunta_bridge::domain::event::{DecisionKind, RunStatus};
    use yunta_bridge::domain::id::{DecisionId, NodePath, OptionId, RunId, SessionId};
    use yunta_bridge::domain::meter::{Meter, Metered};
    use yunta_bridge::domain::spend::{Measure, SpendLimit, Usd, Used};
    use yunta_bridge::domain::visits::RepeatVisits;
    use yunta_bridge::protocol::views::{
        DecisionMenuEntry, DecisionView, FindingView, NoteDestination, NoteState, NoteView,
        WrittenAmount,
    };
    use yunta_bridge::render::stories::sample_limit_decision;

    use super::*;

    /// Slack refuses a whole message for one button or one title that is too long.
    #[test]
    fn a_label_is_cut_to_what_slack_takes() {
        let long = "Confirm: approve-with-very-long-option-identifier";
        let cut = truncate_slack_label(long, SLACK_LABEL_MAX_CHARS);
        assert_eq!(cut, "Confirm: approve-with...");
        assert_eq!(cut.chars().count(), SLACK_LABEL_MAX_CHARS);
    }

    /// A run near its limit, with seven agents in one step.
    fn run_at_work() -> RunView {
        let agent = |seq: u64| {
            json!({
                "id": SessionId::from_parts(seq, 0), "node": "implement", "visit": 1,
                "agent_profile": "builder", "provider": "antigravity", "model": "gemini-4-neon",
                "model_name": "Gemini 4 Neon", "active": true, "standing": "running",
                "backend": "seatbelt",
            })
        };
        let used = |cost: &str| Used {
            cost: Usd::parse(cost).expect("an amount"),
            tokens: 8_190_000,
            unpriced_tokens: 0,
        };
        let meter = Meter::read(Metered {
            spent: used("16.752577"),
            in_progress: used("5.56"),
            limit: SpendLimit::only(Measure::Cost, 25_000_000),
            ..Metered::default()
        });
        serde_json::from_value(json!({
            "id": RunId::example(), "revision": 214, "workflow": "fragua", "status": "running",
            "request": "Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow",
            "base_sha": "4f1c2ab", "head_commit": "9be0d31",
            "route": { "nodes": [
                { "path": "implement", "kind": "tasks", "in_walk": true,
                  "standing": { "kind": "running" }, "visits": 1 },
            ] },
            "tasks": [], "decisions": [], "findings": [], "trees": [], "delivery": [],
            "sessions": (0..7).map(agent).collect::<Vec<_>>(),
            "usage": { "meter": meter, "models": [], "steps": [] },
            "repeat_visits": RepeatVisits::default(),
        }))
        .expect("a run")
    }

    /// Each section and button of `blocks`, in order: its text, or its label with where it leads.
    fn read(blocks: &[Block<'static>]) -> Vec<String> {
        let words = |text: &Value| text["text"].as_str().unwrap_or_default().to_owned();
        let mut read = Vec::new();
        for block in blocks {
            let block = serde_json::to_value(block).expect("a block");
            if block["type"] == "section" {
                read.push(words(&block["text"]));
            }
            for button in block["elements"].as_array().into_iter().flatten() {
                let leads = button.get("url").unwrap_or(&button["value"]);
                let leads = leads.as_str().unwrap_or_default();
                read.push(format!("[{}] {leads}", words(&button["text"])));
            }
        }
        read
    }

    /// Reached by: `crates/render/src/views.rs`, `crates/render/src/usage.rs`, `crates/domain/src/meter.rs`
    #[test]
    fn a_run_says_what_it_does_and_its_meter_with_the_buttons_that_open_it() {
        let run = run_at_work();
        let (plain, blocks) = build_run_message(&run, None, Some("https://yunta.example"));
        let page = format!("https://yunta.example/runs/{}", run.id);
        assert_eq!(
            read(&blocks),
            [
                "Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow\n\n\
                 Working on implement, 7 agents\n\n\
                 `█████████████▓▓▓▓▓░░` $22.31 of $25, $2.69 left"
                    .to_owned(),
                format!("[Open run] {page}"),
                format!("[Raise the limit] {page}?raise=limit"),
            ]
        );
        assert!(plain.contains("$22.31 of $25, $2.69 left"), "{plain}");
        assert!(!plain.contains('█'), "nobody listens to a bar: {plain}");

        let mut unlimited = run.clone();
        unlimited.usage.meter = Meter::read(Metered {
            spent: Used {
                cost: Usd::from_micros(3_950_000),
                tokens: 2_050_000,
                unpriced_tokens: 0,
            },
            ..Metered::default()
        });
        let (_, blocks) = build_run_message(&unlimited, None, Some("https://yunta.example"));
        assert_eq!(read(&blocks).last(), Some(&format!("[Open run] {page}")));
        assert_eq!(read(&build_run_message(&run, None, None).1).len(), 1);
    }

    /// Reached by: `crates/domain/src/grant.rs`, `crates/render/src/plan.rs`
    #[test]
    fn a_run_at_its_limit_offers_each_amount_and_signs_none() {
        let decision = sample_limit_decision();
        let answer = |amount: &str| {
            let (run, id) = (&decision.run, &decision.id);
            format!("[Grant {amount}] {run}:{id}:grant:{amount}")
        };
        let amounts = ["$5", "$7", "$10", "$25"].map(answer);

        let mut run = run_at_work();
        run.status = RunStatus::Waiting;
        let (_, blocks) = build_run_message(&run, Some(&decision), None);
        let read_run = read(&blocks);
        assert!(
            read_run[0].contains(
                "The run reached its limit. How should it go on?\n\n$26.45, over the run's limit of $25."
            ),
            "{read_run:?}"
        );
        assert_eq!(read_run[1..], amounts);

        let card = build_decision_card(&decision, None);
        let read_card = read(&card.blocks);
        let (stop, card_amounts) = read_card[1..].split_last().expect("buttons");
        assert_eq!(card_amounts, amounts);
        assert!(stop.starts_with("[Stop run] "), "{stop}");
        let ids: BTreeSet<&str> = card.buttons.iter().map(|b| b.action_id.as_str()).collect();
        assert_eq!(ids.len(), card.buttons.len(), "Slack refuses two equal ids");
    }

    /// The window a person signs says what their amount gives, and takes no text that would stand
    /// in for it.
    #[test]
    fn the_window_of_a_grant_says_its_amount_and_takes_no_note() {
        let mut decision = sample_limit_decision();
        let grant = decision.menu[0].grant.as_mut().expect("the grant");
        grant.written = Some(WrittenAmount::Grants {
            label: "Grant the run $10 more".into(),
            line: "New limit $35, $8.55 left".into(),
            then: None,
        });
        let window = |option: &str| {
            let option = OptionId::parse(option).expect("an option");
            build_confirmation_modal(&decision, &option, None, 7, &BTreeSet::new(), "{}")
        };
        let grants = window("grant");
        let says = grants["blocks"][1]["text"]["text"].as_str().expect("text");
        assert!(says.contains("Grant the run $10 more"), "{says}");
        assert!(says.contains("New limit $35, $8.55 left"), "{says}");
        assert!(!says.contains("$7"), "{says}");
        assert!(!grants.to_string().contains(SLACK_CONFIRM_NOTE_BLOCK_ID));
        assert!(window("stop")
            .to_string()
            .contains(SLACK_CONFIRM_NOTE_BLOCK_ID));
    }

    #[test]
    fn confirmation_modal_separates_note_routing_so_mandatory_disclosures_never_truncate() {
        let mut notes = Vec::new();
        let mut note_routing = Vec::new();
        for idx in 0..30 {
            let part = Part::ChangedFile {
                path: format!("src/deeply/nested/module_{idx}/implementation_file.rs"),
            };
            notes.push(NoteView {
                index: idx + 1,
                author: "alice".to_string(),
                mine: false,
                part: part.clone(),
                passage: None,
                quoted_lines: Vec::new(),
                text: "Ensure careful review".to_string(),
                state: NoteState::Pending,
                answers: Vec::new(),
                passage_status: None,
            });
            note_routing.push(NoteDestination {
                part,
                passage: None,
                target_kind: "node".to_string(),
                target_name: Some("plan".to_string()),
                builder_cannot_edit_proof: false,
            });
        }
        let mut diff_files = BTreeMap::new();
        diff_files.insert(
            "src/lib.rs".to_string(),
            vec![(1, "pub fn x() {}".to_string())],
        );
        let mut settles_findings = BTreeMap::new();
        settles_findings.insert("major".to_string(), 1);
        let decision = DecisionView {
            id: DecisionId::example(),
            run: RunId::example(),
            revision: 1,
            kind: DecisionKind::Gate,
            node: NodePath::parse("approve").expect("node"),
            open: true,
            question: "Approve?".into(),
            detail: None,
            menu: vec![DecisionMenuEntry {
                option: OptionId::parse("approve").expect("opt"),
                offered: true,
                not_offered_reason: None,
                to_node: None,
                next_round: None,
                max_rounds: None,
                next_nodes: Vec::new(),
                next_task_count: None,
                settles_findings,
                note_routing,
                recommended: false,
                label: "Approve".to_string(),
                grant: None,
                leaves_undone: None,
            }],
            recommendation: None,
            plan: None,
            card: None,
            approval: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: Vec::new(),
            proof_files: BTreeMap::new(),
            diff_files,
            findings: vec![FindingView {
                id: "F-1".into(),
                severity: FindingSeverity::Major,
                summary: "Unverified TLS certificate pinning".into(),
                detail: None,
                location: Some("src/lib.rs:1".into()),
                settled: false,
                proposed_criterion: None,
                answer: None,
            }],
            notes,
            opened_places: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: Default::default(),
            about_the_checks: false,
            launch_issues: Vec::new(),
            config_drift: None,
            stopped_on: None,
            may_not_fit: None,
        };
        let places = decision_review_places(&decision);
        assert_eq!(places.first().map(String::as_str), Some("overview"));
        assert!(places.iter().any(|p| p == "file:src/lib.rs"));
        assert!(places.iter().any(|p| p == "findings"));

        let modal = build_confirmation_modal(
            &decision,
            &OptionId::parse("approve").expect("opt"),
            None,
            7,
            &BTreeSet::new(),
            "{}",
        );
        let blocks = modal["blocks"].as_array().expect("blocks array");
        assert!(
            blocks.len() >= 3,
            "expected summary + mandatory disclosures + separate note-routing block, got {blocks:?}"
        );
        let mandatory_text = blocks[1]["text"]["text"].as_str().expect("mandatory text");
        let routing_text = blocks[2]["text"]["text"].as_str().expect("routing text");
        assert!(
            mandatory_text.contains("major") || mandatory_text.contains("findings"),
            "mandatory block must retain major findings despite 30 long notes: {mandatory_text}"
        );
        assert!(
            mandatory_text.contains("unopened") || mandatory_text.contains("overview"),
            "mandatory block must retain unopened places despite 30 long notes: {mandatory_text}"
        );
        assert!(
            routing_text.contains("Note routing:"),
            "note routing must live in separate block: {routing_text}"
        );
    }

    #[test]
    fn confirmation_modal_thirty_proof_notes_never_truncate_mandatory_disclosures() {
        let mut notes = Vec::new();
        let mut note_routing = Vec::new();
        for idx in 0..30 {
            let part = Part::ChangedFile {
                path: format!("tests/proofs/deeply/nested/suite_{idx}/verification_proof_case.rs"),
            };
            notes.push(NoteView {
                index: idx + 1,
                author: "alice".to_string(),
                mine: false,
                part: part.clone(),
                passage: None,
                quoted_lines: Vec::new(),
                text: "Adjust proof assertion for edge case".to_string(),
                state: NoteState::Pending,
                answers: Vec::new(),
                passage_status: None,
            });
            note_routing.push(NoteDestination {
                part,
                passage: None,
                target_kind: "node".to_string(),
                target_name: Some("build".to_string()),
                builder_cannot_edit_proof: true,
            });
        }
        let mut diff_files = BTreeMap::new();
        diff_files.insert(
            "src/auth.rs".to_string(),
            vec![(1, "pub fn verify() {}".to_string())],
        );
        let mut settles_findings = BTreeMap::new();
        settles_findings.insert("blocking".to_string(), 1);
        let decision = DecisionView {
            id: DecisionId::example(),
            run: RunId::example(),
            revision: 1,
            kind: DecisionKind::Gate,
            node: NodePath::parse("approve").expect("node"),
            open: true,
            question: "Approve?".into(),
            detail: None,
            menu: vec![DecisionMenuEntry {
                option: OptionId::parse("approve").expect("opt"),
                offered: true,
                not_offered_reason: None,
                to_node: None,
                next_round: None,
                max_rounds: None,
                next_nodes: Vec::new(),
                next_task_count: None,
                settles_findings,
                note_routing,
                recommended: false,
                label: "Approve".to_string(),
                grant: None,
                leaves_undone: None,
            }],
            recommendation: None,
            plan: None,
            card: None,
            approval: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: Vec::new(),
            proof_files: BTreeMap::new(),
            diff_files,
            findings: vec![FindingView {
                id: "F-BLOCK".into(),
                severity: FindingSeverity::Blocking,
                summary: "Missing signature replay defense".into(),
                detail: None,
                location: Some("src/auth.rs:1".into()),
                settled: false,
                proposed_criterion: None,
                answer: None,
            }],
            notes,
            opened_places: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: Default::default(),
            about_the_checks: false,
            launch_issues: Vec::new(),
            config_drift: None,
            stopped_on: None,
            may_not_fit: None,
        };

        let modal = build_confirmation_modal(
            &decision,
            &OptionId::parse("approve").expect("opt"),
            None,
            9,
            &BTreeSet::new(),
            "{}",
        );
        let blocks = modal["blocks"].as_array().expect("blocks array");
        assert_eq!(blocks.len(), 4);
        assert_eq!(
            blocks[3]["block_id"].as_str(),
            Some(SLACK_CONFIRM_NOTE_BLOCK_ID)
        );
        let mandatory_text = blocks[1]["text"]["text"].as_str().expect("mandatory text");
        let routing_text = blocks[2]["text"]["text"].as_str().expect("routing text");
        assert!(
            mandatory_text.contains("Accepts blocking: Missing signature replay defense (F-BLOCK)"),
            "30 proof warnings must never push blocking finding out of mandatory block: {mandatory_text}"
        );
        assert!(
            mandatory_text.contains("Unopened places: overview, file:src/auth.rs, findings."),
            "30 proof warnings must never push unopened places out of mandatory block: {mandatory_text}"
        );
        assert!(
            !mandatory_text.contains("builder cannot edit proof files"),
            "proof warnings must be routed out of the mandatory block: {mandatory_text}"
        );
        assert!(
            routing_text.contains("builder cannot edit proof files"),
            "proof warnings must remain visible in the note-routing block: {routing_text}"
        );
    }

    /// The review shows the outstanding risk, the proof boundary, what a yes starts and how far the
    /// run goes then, and the route each choice takes. The dialog of the yes says it again.
    /// Reached by: `crates/render/src/plan.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn review_card_shows_the_consequences_without_sharing_private_content() {
        let mut review = yunta_bridge::render::stories::sample_plan_review_decision();
        review.questions = Some(yunta_bridge::domain::document::QuestionsDocument::example());
        review.notes[0].text = "PRIVATE_NOTE".into();
        let card = build_decision_card(&review, Some("https://review.example/case"));
        assert!(card.buttons.is_empty());
        let blocks = serde_json::to_string(&card.blocks).expect("blocks");
        assert!(blocks.contains("https://review.example/case"));
        assert!(!blocks.contains("PRIVATE_NOTE") && !blocks.contains("PRIVATE_INPUT"));
        let body = card.plain_fallback;
        for line in [
            "Support global pack flag",
            "Undo: ",
            "Document fallback when HOME is unset",
            "implement",
            "1 more time after this",
            "Required answers: 1",
            "proof",
        ] {
            assert!(body.contains(line), "{body}");
        }
        let approval = review.approval.as_ref().unwrap().lines(None);
        assert!(approval.iter().all(|line| body.contains(line)), "{body}");
        let dialog = |option: &str| {
            let option = OptionId::parse(option).unwrap();
            let opened = BTreeSet::new();
            build_confirmation_modal(&review, &option, None, 1, &opened, "").to_string()
        };
        let (yes, no) = (dialog("approve"), dialog("adjust"));
        assert!(approval.iter().all(|line| yes.contains(line)), "{yes}");
        assert!(!approval.iter().any(|line| no.contains(line)), "{no}");
        assert!(!body.contains("PRIVATE_NOTE"));
        assert!(!body.contains("/yunta decide"));
        review
            .operation_inputs
            .insert("id".into(), "PRIVATE_INPUT".into());
        let restricted = build_decision_card(&review, None).plain_fallback;
        assert!(!restricted.contains("PRIVATE_INPUT"));
        assert!(!restricted.contains("Document fallback when HOME is unset"));
        assert!(!restricted.contains("Support global pack flag"));
        assert!(!approval.iter().any(|line| restricted.contains(line)));
        review.kind = yunta_bridge::domain::event::DecisionKind::Failure;
        review.question = "PRIVATE_ERROR".into();
        let failure = build_decision_card(&review, None).plain_fallback;
        assert!(!failure.contains("PRIVATE_ERROR"));
    }

    /// Whoever writes a plan or a review calls nobody and links nothing in the chat.
    /// Reached by: `crates/render/src/plan.rs`, `crates/render/src/plan/literal.rs`
    #[test]
    fn what_a_plan_quotes_is_no_mention_and_no_link() {
        let mut review = yunta_bridge::render::stories::sample_plan_review_decision();
        let quoted = "Tell <!channel> and <@U0123456> of <https://evil.example|this>";
        if let Some(plan) = &mut review.plan {
            plan.claim = quoted.into();
        }
        if let Some(approval) = &mut review.approval {
            approval.starts = quoted.into();
        }
        review.findings[0].summary = quoted.into();
        let card = build_decision_card(&review, None);
        let said = card.messages.join("\n");
        assert_eq!(said.matches("&lt;!channel&gt;").count(), 3, "{said}");
        let yes = OptionId::parse("approve").unwrap();
        let dialog = build_confirmation_modal(&review, &yes, None, 1, &BTreeSet::new(), "");
        for said in [said, dialog.to_string()] {
            for link in ["<!", "<@", "<http"] {
                assert!(!said.contains(link), "{link} in {said}");
            }
        }
    }

    #[test]
    fn decision_card_and_modal_never_print_operation_inputs() {
        let decision = DecisionView {
            id: DecisionId::example(),
            run: RunId::example(),
            revision: 1,
            kind: DecisionKind::Gate,
            node: NodePath::parse("approve").expect("node"),
            open: true,
            question: "Approve?".into(),
            detail: None,
            menu: vec![DecisionMenuEntry {
                option: OptionId::parse("approve").expect("opt"),
                offered: true,
                not_offered_reason: None,
                to_node: None,
                next_round: None,
                max_rounds: None,
                next_nodes: Vec::new(),
                next_task_count: None,
                settles_findings: BTreeMap::new(),
                note_routing: Vec::new(),
                recommended: false,
                label: "Approve".to_string(),
                grant: None,
                leaves_undone: None,
            }],
            recommendation: None,
            plan: None,
            card: None,
            approval: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: Vec::new(),
            proof_files: BTreeMap::new(),
            diff_files: BTreeMap::new(),
            findings: Vec::new(),
            notes: Vec::new(),
            opened_places: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: BTreeMap::from([(
                "order-id".to_string(),
                "SECRET_OPERATION_INPUT_99".to_string(),
            )]),
            about_the_checks: false,
            launch_issues: Vec::new(),
            config_drift: None,
            stopped_on: None,
            may_not_fit: None,
        };

        let card = build_decision_card(&decision, None);
        let card_json = serde_json::to_string(&card).expect("serialize card");
        assert!(
            !card_json.contains("SECRET_OPERATION_INPUT_99"),
            "Slack decision card must never print operation_inputs: {card_json}"
        );

        let modal = build_confirmation_modal(
            &decision,
            &OptionId::parse("approve").expect("opt"),
            None,
            1,
            &BTreeSet::new(),
            "{}",
        );
        let modal_json = serde_json::to_string(&modal).expect("serialize modal");
        assert!(
            !modal_json.contains("SECRET_OPERATION_INPUT_99"),
            "Slack confirmation modal must never print operation_inputs: {modal_json}"
        );
    }
}
