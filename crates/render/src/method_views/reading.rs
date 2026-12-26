//! What a person opens to read a run: what its agents said, a plan with its proofs, and the
//! files it changed.

use std::collections::BTreeMap;

use surco_core::{Block, CodeLine, CodeLineRole, Document, RichText, TableRow};
use surco_tokens::Tone;
use yunta_domain::id::SessionId;
use yunta_protocol::thread::{ChangedLine, ChangedLineKind, FileChange, RunChanges, RunPlan};
use yunta_protocol::views::{SessionView, ToolCallView, VoiceMessage};

use crate::blocks::{
    cell_plain, cell_toned, col_left, col_right, note, prose, section, table_block, titled_doc,
};
use crate::plan::{append_plan_places, BesidePlan};
use crate::views::session_model;
use crate::voice::{self, CallStatus};

/// Renders what agents said and did, one section for each session, in the order they began. A
/// session of `sessions` is named after who worked; any other by its id.
#[must_use]
pub fn render_run_voice(messages: &[VoiceMessage], sessions: &[SessionView]) -> Document {
    let doc = titled_doc("What the agent said");
    if messages.is_empty() {
        return doc.with(prose("Nothing was said here."));
    }
    let mut spoken: BTreeMap<&SessionId, Vec<&VoiceMessage>> = BTreeMap::new();
    for message in messages {
        spoken.entry(&message.session_id).or_default().push(message);
    }
    let mut spoken: Vec<_> = spoken.into_iter().collect();
    spoken.sort_by_key(|(_, said)| said.first().map(|message| message.at));
    spoken.into_iter().fold(doc, |doc, (id, said)| {
        let title = sessions
            .iter()
            .find(|session| session.id == *id)
            .map_or_else(
                || format!("session {id}"),
                |session| format!("{} · {}", session.runner, session_model(session)),
            );
        doc.with(section(
            title,
            said.into_iter().flat_map(spoken_blocks).collect(),
        ))
    })
}

fn spoken_blocks(message: &VoiceMessage) -> Vec<Block> {
    if let Some(tool) = &message.tool_call {
        return vec![note(tool_line(tool, CallStatus::of(&message.kind)))];
    }
    message
        .text
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
        .map(prose)
        .collect()
}

/// `Bash  cargo test  failed, exit 101, 1.2 s`.
fn tool_line(tool: &ToolCallView, status: CallStatus) -> String {
    let mut line = tool.name.clone();
    let preview = voice::preview(tool);
    if !preview.is_empty() {
        line.push_str(&format!("  {preview}"));
    }
    line.push_str(&format!("  {}", status.words()));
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
        caption: (file.cut > 0).then(|| format!("{} more changed lines are not shown", file.cut)),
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
