//! What a person opens to read a run: what its agents said, a plan with its proofs, and the
//! files it changed.

use std::collections::BTreeMap;

use surco_core::{Block, CodeLine, CodeLineRole, Document, RichText, TableRow};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::id::SessionId;
use yunta_domain::mark::Marked;
use yunta_domain::relay::{conversations, Figure};
use yunta_domain::session_model::StandInView;
use yunta_protocol::thread::{ChangedLine, ChangedLineKind, FileChange, RunChanges, RunPlan};
use yunta_protocol::views::{SessionView, ToolCallView, VoiceMessage};

use crate::blocks::{
    cell_plain, cell_toned, col_left, col_right, note, prose, section, table_block, titled_doc,
};
use crate::plan::{append_plan_places, BesidePlan};
use crate::relay::{role_of, Entry, Shown};
use crate::voice::{self, CallStatus};

/// Renders what agents said and did, one section for each conversation, in the order they began.
/// The reader opened the ones of `sessions` that `opened` says, and a conversation is told as far
/// as they go. A session that `sessions` does not have goes by its id.
#[must_use]
pub fn render_run_voice(
    messages: &[VoiceMessage],
    sessions: &[SessionView],
    opened: impl Fn(&SessionView) -> bool,
) -> Document {
    let doc = titled_doc("What the agent said");
    if messages.is_empty() {
        return doc.with(prose("Nothing was said here."));
    }
    let entries = messages.iter().enumerate();
    let entries: Vec<_> = entries
        .map(|(at, message)| Entry::of_message(at, message))
        .collect();
    let is_open = |id: &SessionId| sessions.iter().any(|it| it.id == *id && opened(it));
    let mut spoken: Vec<_> = conversations(sessions)
        .iter()
        .filter_map(|conversation| {
            let so_far = conversation.as_it_grew();
            let conversation = so_far.filter(|it| opened(it.last())).last()?;
            let first = messages
                .iter()
                .find(|it| conversation.has(&it.session_id))?;
            let figure = conversation.figure_in(&opened).to_string();
            let title = format!("{} · {figure}", role_of(&conversation));
            let shown = Shown::in_a_row(&conversation, &entries, is_open);
            Some((first.at, title, told(messages, shown, &figure)))
        })
        .collect();
    let mut unknown: BTreeMap<&SessionId, Vec<&VoiceMessage>> = BTreeMap::new();
    for message in messages {
        if !sessions.iter().any(|it| it.id == message.session_id) {
            unknown
                .entry(&message.session_id)
                .or_default()
                .push(message);
        }
    }
    spoken.extend(unknown.into_iter().filter_map(|(id, said)| {
        let first = said.first()?.at;
        Some((first, format!("session {id}"), told_alone(&said)))
    }));
    spoken.sort_by_key(|(first, ..)| *first);
    let sections = spoken.into_iter();
    sections.fold(doc, |doc, (_, title, said)| doc.with(section(title, said)))
}

/// What the reader sees of `messages` in a conversation, with a line wherever somebody else works
/// from there on: the relay another model comes in by, or the name of the one that is back. The
/// title says `figure`, and a relay right under it does not say it again.
fn told(messages: &[VoiceMessage], shown: Vec<Shown>, figure: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut works: Option<String> = None;
    for line in shown {
        match line {
            Shown::Relay(relay, _) => {
                works = relay
                    .figure
                    .parts()
                    .last()
                    .map(|(_, part)| part.name.clone());
                let relay = relay.figure.to_string();
                if !blocks.is_empty() || relay != figure {
                    blocks.push(note(relay));
                }
            }
            Shown::Said(said, _) => {
                let name = said.author.name;
                let before = works.replace(name.clone());
                if before.is_some_and(|before| before != name) {
                    blocks.push(note(name));
                }
                blocks.extend(messages.get(said.at).into_iter().flat_map(spoken_blocks));
            }
        }
    }
    blocks
}

/// The same for the messages of a session nobody described: each says which model it is of, when
/// it is not the one of the session.
fn told_alone(messages: &[&VoiceMessage]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut works: Option<&StandInView> = None;
    for (at, message) in messages.iter().enumerate() {
        let by = message.stand_in.as_deref();
        match (works, by) {
            (Some(before), Some(by)) if before.is_same_model(by) => {}
            (_, Some(by)) => {
                // The CLI can say why after the first of it.
                let same = |it: &&StandInView| it.is_same_model(by);
                let stretch = messages.iter().skip(at);
                let mut stretch = stretch.map_while(|it| it.stand_in.as_deref().filter(same));
                let by = stretch.find(|it| it.because.is_some()).unwrap_or(by);
                blocks.push(note(Figure::of_stand_in(by, None).to_string()));
            }
            (Some(before), None) => blocks.push(note(before.from.clone())),
            (None, None) => {}
        }
        works = by;
        blocks.extend(spoken_blocks(message));
    }
    blocks
}

fn spoken_blocks(message: &VoiceMessage) -> Vec<Block> {
    if let Some(tool) = &message.tool_call {
        return vec![note(tool_line(tool, CallStatus::of(&message.kind)))];
    }
    let mut blocks = Vec::new();
    let mut text = message.text.as_str();
    while let Some((plain, info, body)) = split_fence(text, |info| !info.contains('`')) {
        let Some((code, _, rest)) = split_fence(body, str::is_empty) else {
            break;
        };
        blocks.extend(paragraphs(plain));
        blocks.push(Block::CodeBlock {
            title: None,
            caption: None,
            language: info.split_whitespace().next().map(str::to_owned),
            lines: code.lines().map(CodeLine::new).collect(),
        });
        text = rest;
    }
    blocks.extend(paragraphs(text));
    blocks
}

/// The text before a fence, the label on its line, and the text after it.
fn split_fence(text: &str, accepts: impl Fn(&str) -> bool) -> Option<(&str, &str, &str)> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if let Some(info) = line.trim().strip_prefix("```").filter(|info| accepts(info)) {
            let (before, rest) = text.split_at(at);
            return Some((before, info, rest.strip_prefix(line)?));
        }
        at += line.len();
    }
    None
}

fn paragraphs(text: &str) -> impl Iterator<Item = Block> + '_ {
    text.split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
        .map(prose)
}

/// `Bash  cargo test  failed, exit 101, 1.2 s`.
fn tool_line(tool: &ToolCallView, status: CallStatus) -> String {
    let mut line = tool.name.clone();
    let preview = voice::preview(tool);
    if !preview.is_empty() {
        line.push_str(&format!("  {preview}"));
    }
    line.push_str(&format!("  {}", status.word()));
    if let Some(code) = tool.exit_code.filter(|code| *code != 0) {
        line.push_str(&format!(", exit {code}"));
    }
    if let Some(took) = tool.duration_ms {
        line.push_str(&format!(", {}", voice::duration(took)));
    }
    line
}

/// Renders a plan of a run the way the gate that shows it does, without what only a gate has.
#[must_use]
pub fn render_run_plan(plan: &RunPlan) -> Document {
    append_plan_places(titled_doc("Plan"), &BesidePlan::of_plan(plan), &plan.plan)
}

/// Renders the files a run changed, with the lines of the one the reader asked for.
#[must_use]
pub fn render_run_changes(changes: &RunChanges) -> Document {
    let doc = titled_doc("Changes");
    if let Some(why) = &changes.unavailable {
        return doc.with(prose(why));
    }
    if changes.files.is_empty() {
        return doc.with(prose("The run changed no files."));
    }
    let counts = changes.files.iter().map(|file| {
        (
            file.previous_path.as_deref(),
            file.path.as_str(),
            file.added,
            file.removed,
        )
    });
    let doc = doc.with(files_table(counts));
    changes
        .files
        .iter()
        .filter(|file| !file.lines.is_empty())
        .fold(doc, |doc, file| doc.with(changed_lines(file)))
}

/// Every file of a change with its lines added and removed: the path it had, when it moved, and
/// the one it has.
pub(super) fn files_table<'a>(
    files: impl IntoIterator<Item = (Option<&'a str>, &'a str, usize, usize)>,
) -> Block {
    let rows = files.into_iter().map(|(before, path, added, removed)| {
        TableRow::new(vec![
            cell_plain(match before {
                Some(before) => format!("{before} -> {path}"),
                None => path.to_owned(),
            }),
            cell_toned(Tone::Success, format!("+{added}")),
            cell_toned(Tone::Danger, format!("-{removed}")),
        ])
    });
    table_block(
        vec![col_left("File"), col_right("Added"), col_right("Removed")],
        rows.collect(),
    )
}

fn changed_lines(file: &FileChange) -> Block {
    Block::CodeBlock {
        title: Some(file.path.clone()),
        caption: (file.cut > 0).then(|| {
            counted(
                file.cut,
                "more changed line is not shown",
                "more changed lines are not shown",
            )
        }),
        language: None,
        lines: file.lines.iter().map(changed_line).collect(),
    }
}

fn changed_line(line: &ChangedLine) -> CodeLine {
    let number = |n: Option<usize>| n.and_then(|n| u32::try_from(n).ok());
    CodeLine::new(RichText::plain(&line.text))
        .diff_numbers(number(line.old), number(line.new))
        .role(match line.kind {
            ChangedLineKind::Context => CodeLineRole::Context,
            ChangedLineKind::Added => CodeLineRole::Added,
            ChangedLineKind::Removed => CodeLineRole::Removed,
        })
}

#[cfg(test)]
mod tests {
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;
    use yunta_domain::id::{RunId, Timestamp};

    use super::*;

    /// Reached by: `crates/protocol/src/views.rs`, `crates/render/src/blocks.rs`
    #[test]
    fn reading_an_agents_code_keeps_indentation_and_blank_lines() {
        let yaml = "nodes:\n  check:\n    kind: command\n\n  review:\n    kind: gate";
        let message = VoiceMessage {
            run_id: RunId::example(),
            session_id: SessionId::example(),
            seq: 1,
            first_seq: 1,
            at: Timestamp::from_millis(0),
            turn: Some(1),
            tool_call: None,
            kind: "voice".into(),
            text: format!("Review this.\n```yaml\n{yaml}\n```\nDoes it fit?"),
            stand_in: None,
        };
        let page = render_run_voice(&[message], &[], |_| true);
        let terminal = Terminal::new(
            80,
            Theme::dark(),
            ColorDepth::Plain,
            GlyphSet::Unicode,
            false,
        );
        let text = terminal.draw(&page);
        assert!(
            text.contains(&format!("Review this.\n\nyaml\n{yaml}\n\nDoes it fit?")),
            "{text}"
        );
        let markdown = surco_markdown::page(&page);
        assert!(
            markdown.contains(&format!("```yaml\n{yaml}\n```")),
            "{markdown}"
        );
    }
}
